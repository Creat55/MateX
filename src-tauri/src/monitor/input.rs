// =====================================================================
//  monitor/input.rs
//  ---------------------------------------------------------------------
//  v3 插件输入事件管道：全局键盘钩子（WH_KEYBOARD_LL）+ 剪贴板监听。
//
//  安装策略：
//    - 至少一个 v3 插件声明 INPUT_KEYBOARD 时，安装低级键盘钩子
//    - 至少一个 v3 插件声明 INPUT_CLIPBOARD 时，注册剪贴板格式监听器
//  两者独立，按需启用。无 v3 输入插件时此模块零开销。
//  插件运行期才加载成功（启动时加载失败）时，经 WM_ENSURE_KEYBOARD_HOOK 补装钩子；
//  最后一个声明键盘的插件卸载后不拆除——钩子常驻空转，避免反复装卸引发副作用。
//
//  线程模型：
//    - 键盘钩子回调由系统在安装它的线程（monitor 线程）消息循环中派发，
//      与 window_proc 同线程，无需锁保护函数指针表（init 后只读）。
//    - 剪贴板事件通过 WM_CLIPBOARDUPDATE 到达 window_proc，同样在 monitor 线程。
//
//  拦截语义：
//    - 任一插件的 keyboard_hook 返回 true → 拦截（不传递给后续钩子/目标窗口）
//    - 剪贴板事件不拦截，仅通知
// =====================================================================

use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::Mutex;

use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EnumClipboardFormats, OpenClipboard, RemoveClipboardFormatListener,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, KBDLLHOOKSTRUCT, LLKHF_INJECTED, PostMessageW, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, WH_KEYBOARD_LL,
    WM_KEYDOWN, WM_SYSKEYDOWN,
};

use monitor_plugin_abi::v3::{
    ClipboardEvent, KeyEvent, PluginClipboardEventFn, PluginKeyboardHookFn, MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_WIN,
};

use crate::error::AppError;

// 剪贴板格式常量（windows crate 分散在多个模块，这里用已知值更清晰）
const CF_TEXT: u32 = 1;
const CF_BITMAP: u32 = 2;
const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;

// =====================================================================
//  全局状态（分发表与物理钩子解耦）
//  ---------------------------------------------------------------------
//  分发表（KEYBOARD_HOOKS / CLIPBOARD_HOOKS）：可运行时刷新。
//  它只包含"当前启用的插件"（mask != 0，由 collect 过滤），插件被关闭后
//  通过 refresh_* 从表中移出 → 后台不再响应事件，达到真正停用。
//  物理钩子（WH_KEYBOARD_LL / AddClipboardFormatListener）：安装一次，
//  只要仍存在声明对应输入的插件就保持安装；分发表为空时钩子空转无副作用。
// =====================================================================

/// 键盘分发表：mask != 0 的插件的键盘钩子函数指针（可刷新）。
/// 一并记录 plugin_id：调用前经 LIVE 调用门校验指针仍有效（插件可能已被热卸载）。
static KEYBOARD_HOOKS: Mutex<Vec<(String, PluginKeyboardHookFn)>> = Mutex::new(Vec::new());

/// 剪贴板分发表：mask != 0 的插件的剪贴板回调函数指针（可刷新）
static CLIPBOARD_HOOKS: Mutex<Vec<(String, PluginClipboardEventFn)>> = Mutex::new(Vec::new());

/// 键盘钩子句柄（卸载用，0 = 未安装）
static KEYBOARD_HHOOK: AtomicIsize = AtomicIsize::new(0);

/// repeat 检测：记录上次按键的 vk 和 down 状态
static LAST_VK: AtomicU32 = AtomicU32::new(0);
static LAST_DOWN: AtomicBool = AtomicBool::new(false);

// =====================================================================
//  安装 / 卸载 / 刷新
// =====================================================================

/// 安装物理输入钩子/监听器。
///
/// `declare_keyboard` / `declare_clipboard` 表示"是否存在声明对应输入的 v3 插件"
/// （与当前是否启用无关）——有则安装物理钩子，保证之后被启用时能立即生效。
/// 分发表由 install 之后的 `refresh_keyboard` / `refresh_clipboard` 填充。
///
/// 返回 `(键盘钩子是否可用, 剪贴板监听是否可用, 安装错误)`。第三个元素由调用方
/// 转交 PluginManager，走既有的「插件加载错误」上报路径，让前端能提示用户
/// 「快捷键不可用」——不新增 IPC 通道。
///
/// # Safety
/// 调用方需保证：hwnd 有效；调用线程拥有消息循环（monitor 线程）；
/// 传入的信号与插件加载状态在 uninstall 调用前保持有效（DLL 不卸载）。
pub unsafe fn install(hwnd: HWND, declare_keyboard: bool, declare_clipboard: bool) -> (bool, bool, Vec<AppError>) {
    // 物理钩子按「是否存在声明对应输入的插件」安装；运行期首次加载出这类插件时
    // 由 [`ensure_keyboard_hook`] 补装，最后一个卸载时不拆除（常驻空转）。
    let (kb_ok, errors) = if declare_keyboard {
        unsafe { install_keyboard() }
    } else {
        (false, Vec::new())
    };

    let cb_ok = if !declare_clipboard {
        false
    } else {
        unsafe { AddClipboardFormatListener(hwnd) }.is_ok()
    };

    (kb_ok, cb_ok, errors)
}

/// 安装全局键盘钩子（幂等）。返回 (是否可用, 安装错误)。
///
/// # Safety
/// 必须在拥有消息循环的线程（monitor 线程）调用，钩子回调投递到安装线程队列。
unsafe fn install_keyboard() -> (bool, Vec<AppError>) {
    if KEYBOARD_HHOOK.load(Ordering::Relaxed) != 0 {
        return (true, Vec::new()); // 已安装，幂等
    }
    match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0) } {
        Ok(hhook) => {
            KEYBOARD_HHOOK.store(hhook.0 as isize, Ordering::Relaxed);
            (true, Vec::new())
        }
        Err(e) => {
            // 失败常见原因：进程权限/完整性级别不足（UIPI 限制全局钩子）、会话隔离。
            // 明确记录 GetLastError，并把错误交给上层进入插件加载错误队列，
            // 否则用户只会看到"快捷键无反应"却没有任何解释。
            let code = unsafe { GetLastError() };
            eprintln!("[v3] 全局键盘钩子安装失败：GetLastError={}，{e}", code.0);
            (false, vec![AppError::PluginError(crate::t!("error.keyboard_hook_install", code.0, format!("{e}")))])
        }
    }
}

/// 运行期补装键盘钩子：插件启动时加载失败、之后才加载成功时调用。
///
/// 已安装则幂等返回 true。只补装、不拆除——钩子随监控窗口常驻，最后一个声明键盘的
/// 插件卸载后分发表为空、钩子空转，避免反复装/卸引发按键丢失等副作用。
///
/// # Safety
/// 必须在 monitor 线程调用。
pub unsafe fn ensure_keyboard_hook() -> (bool, Vec<AppError>) {
    unsafe { install_keyboard() }
}

/// 从任意线程请求补装键盘钩子（投递消息到 monitor 线程执行真正的安装）。
pub fn request_keyboard_hook() {
    let hwnd = HWND(crate::monitor::MONITOR_HWND.load(Ordering::Relaxed));
    if hwnd.0 != 0 {
        unsafe {
            let _ = PostMessageW(hwnd, crate::monitor::wm::WM_ENSURE_KEYBOARD_HOOK, WPARAM(0), LPARAM(0));
        }
    }
}

/// 刷新键盘分发表（前端开关变化后调用）。mask!=0 的插件由调用方经 collect 过滤。
pub fn refresh_keyboard(hooks: Vec<(String, PluginKeyboardHookFn)>) {
    let mut guard = KEYBOARD_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
    *guard = hooks;
}

/// 刷新剪贴板分发表（前端开关变化后调用）。
pub fn refresh_clipboard(hooks: Vec<(String, PluginClipboardEventFn)>) {
    let mut guard = CLIPBOARD_HOOKS.lock().unwrap_or_else(|e| e.into_inner());
    *guard = hooks;
}

/// 卸载键盘钩子和剪贴板监听。窗口销毁前调用。
///
/// # Safety
/// hwnd 必须是 install 时传入的同一个窗口。
pub unsafe fn uninstall(hwnd: HWND) {
    let raw = KEYBOARD_HHOOK.swap(0, Ordering::Relaxed);
    if raw != 0 {
        let _ = unsafe { UnhookWindowsHookEx(HHOOK(raw)) };
    }
    // 剪贴板监听随窗口销毁自动取消，但显式移除更干净
    let _ = unsafe { RemoveClipboardFormatListener(hwnd) };
}

// =====================================================================
//  键盘钩子回调
// =====================================================================

/// WH_KEYBOARD_LL 回调：构造 KeyEvent 分发给所有 v3 键盘插件。
///
/// 拦截规则：任一插件返回 true → 返回非零拦截；否则 CallNextHookEx 传递。
/// code < 0 时按约定必须 CallNextHookEx。
unsafe extern "system" fn low_level_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }
    // code == HC_ACTION：wparam 是 WM_KEYDOWN/UP/SYSKEYDOWN/UP
    let kbdll = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };

    // 过滤注入事件（SendInput 模拟的按键）：不传给插件钩子，避免剪贴板插件的
    // simulate_paste 发送的 Ctrl+V 被自己的钩子捕获，导致状态机死循环。
    if kbdll.flags.contains(LLKHF_INJECTED) {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let down = wparam.0 == WM_KEYDOWN as usize || wparam.0 == WM_SYSKEYDOWN as usize;

    let vk = kbdll.vkCode;
    let repeat = down && LAST_VK.load(Ordering::Relaxed) == vk && LAST_DOWN.load(Ordering::Relaxed);
    LAST_VK.store(vk, Ordering::Relaxed);
    LAST_DOWN.store(down, Ordering::Relaxed);

    let event = KeyEvent {
        vk,
        down,
        modifiers: current_modifiers(),
        repeat,
    };

    let hooks = KEYBOARD_HOOKS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for (plugin_id, hook) in &hooks {
        // LIVE 调用门：插件若已热卸载，这里直接跳过，绝不调用悬空函数指针。
        let dispatched = crate::monitor::plugin_manager::keyboard_if_live(plugin_id, *hook, || unsafe { hook(&event as *const KeyEvent) });
        if dispatched == Some(true) {
            // 插件要求拦截：返回非零，不调 CallNextHookEx
            return LRESULT(1);
        }
    }

    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// 读取当前修饰键状态。GetAsyncKeyState 高位为 1 表示按下。
fn current_modifiers() -> u32 {
    let mut m = 0u32;
    if (unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) } as u16) & 0x8000 != 0 {
        m |= MOD_CTRL;
    }
    if (unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) } as u16) & 0x8000 != 0 {
        m |= MOD_SHIFT;
    }
    if (unsafe { GetAsyncKeyState(VK_MENU.0 as i32) } as u16) & 0x8000 != 0 {
        m |= MOD_ALT;
    }
    if (unsafe { GetAsyncKeyState(VK_LWIN.0 as i32) } as u16) & 0x8000 != 0 {
        m |= MOD_WIN;
    }
    m
}

// =====================================================================
//  剪贴板事件分发
// =====================================================================

/// 在 window_proc 收到 WM_CLIPBOARDUPDATE 时调用。
/// 枚举剪贴板当前格式，构造 ClipboardEvent 分发给所有 v3 剪贴板插件。
///
/// 优先级：CF_HDROP（文件）> CF_BITMAP（图片）> CF_UNICODETEXT/CF_TEXT（文本）。
/// 只传递第一个匹配的格式，插件自行决定是否取数据。
pub fn dispatch_clipboard_event() {
    let hooks = CLIPBOARD_HOOKS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if hooks.is_empty() {
        return;
    }
    let format = detect_clipboard_format();
    let event = ClipboardEvent { format };
    for (plugin_id, hook) in &hooks {
        // 同键盘：调用前经 LIVE 调用门校验，插件已卸载则跳过。
        crate::monitor::plugin_manager::clipboard_if_live(plugin_id, *hook, || unsafe { hook(&event as *const ClipboardEvent) });
    }
}

/// 枚举剪贴板可用格式，返回第一个被关心的格式（0 = 无/打开失败）。
fn detect_clipboard_format() -> u32 {
    unsafe {
        if OpenClipboard(None).is_err() {
            return 0;
        }
        let mut found = 0u32;
        let mut cur = 0u32;
        loop {
            cur = EnumClipboardFormats(cur);
            if cur == 0 {
                break;
            }
            // 按优先级：文件 > 图片(DIB > BITMAP) > 文本
            match cur {
                CF_HDROP => {
                    found = CF_HDROP;
                    break;
                }
                CF_DIB => {
                    if found == 0 {
                        found = CF_DIB;
                    }
                }
                CF_BITMAP => {
                    if found == 0 {
                        found = CF_BITMAP;
                    }
                }
                CF_UNICODETEXT | CF_TEXT => {
                    if found == 0 {
                        found = cur;
                    }
                }
                _ => {}
            }
        }
        let _ = CloseClipboard();
        found
    }
}
