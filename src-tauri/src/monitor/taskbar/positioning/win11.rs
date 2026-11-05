// =====================================================================
//  Win11 任务栏策略
//  ---------------------------------------------------------------------
//  Win11 任务栏窗口层次（底部为例）：
//    Shell_TrayWnd
//      ├─ Windows.UI.Composition.DesktopWindowContentBridge  ← 背景层（≈屏宽）
//      ├─ TrayNotifyWnd                                      ← 系统托盘
//      └─ ...
//
//  ★ 探测策略（按可靠性排序，HWND 优先，UIA 备选）：
//
//  1) HWND 路径（主路径，微秒级，修改前已验证可用）：
//       Shell_TrayWnd → ReBarWindow32 → MSTaskSwWClass
//     适用：Win10、旧版 Win11、装了 StartAllBack 等第三方工具的 Win11。
//     MSTaskSwWClass 的 rect 就是"应用图标区"的精确边界（不含 Start 按钮）。
//
//  2) UIA 路径（备选，仅在 HWND 路径失败时使用）：
//     Win11 22H2+ 原生任务栏没有 ReBarWindow32/MSTaskSwWClass HWND，
//     图标由 Windows.UI.Composition 现代图层渲染。此时用 UIA：
//       ElementFromHandle(Shell_TrayWnd)
//         → FindFirst(AutomationId="TaskbarFrame")        ← 整个图标条（含 Start）
//         → FindFirst(子元素 AutomationId="StartButton")  ← Start 按钮
//       图标区左边界 = StartButton.right（Start 按钮右边 = 图标区起点）
//     ★ 不能直接用 TaskbarFrame.rect：它包含 Start 按钮，left≈屏幕左边，
//       会导致 x = left - window_width - gap - start_reserved < 0，误回退到托盘区。
//
//  ★★ 居中判断 —— 优先读注册表 TaskbarAl（最快最稳，不依赖 UIA）：
//       HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced\TaskbarAl
//         0 = 左对齐
//         1 = 居中
//
//  关于 Start 按钮：
//  可用区由 positioning::available_zone 用实际控件 rect 推导（Start/Search 右沿 +
//  图标区边界），不再使用固定宽度预留。
//  =====================================================================

use std::cell::RefCell;
use std::sync::Mutex;
use std::time::Instant;

use windows::core::{w, BSTR, VARIANT};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, TreeScope_Descendants,
    UIA_AutomationIdPropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::*;

// =====================================================================
//  居中判断：注册表优先，UIA 几何回退
//  =====================================================================

/// 读取注册表判断 Win11 任务栏是否居中。
///
/// 注册表路径：
///   HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced\TaskbarAl
///     0 = 左对齐
///     1 = 居中
///
/// 返回：
///   - Some(1) → 居中
///   - Some(0) → 左对齐
///   - None    → 读取失败（注册表不存在 / 权限不足 / 非 Win11）
fn read_taskbar_al_registry() -> Option<u32> {
    unsafe {
        // RRF_RT_REG_DWORD：只接受 REG_DWORD 类型
        let flags = RRF_RT_REG_DWORD;
        let mut value: u32 = 0;
        let mut size: u32 = std::mem::size_of::<u32>() as u32;
        let result = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced"),
            w!("TaskbarAl"),
            flags,
            None,
            Some(&mut value as *mut u32 as *mut core::ffi::c_void),
            Some(&mut size),
        );
        if result.0 == 0 {
            Some(value)
        } else {
            None
        }
    }
}

/// 判断 Win11 任务栏图标是否居中。
///
/// 判定优先级：
///   1) 注册表 TaskbarAl（最快最稳，RDP / 多语言 / 多显示器均可靠）
///   2) UIA 几何计算：图标区中心 vs 任务栏中心，距离 < 宽度 1/16 → 居中
///   3) 都失败 → 默认 false
pub fn is_centered(taskbar_hwnd: HWND, taskbar_rect: &RECT) -> bool {
    // 1) 注册表优先
    if let Some(al) = read_taskbar_al_registry() {
        return al != 0;
    }

    // 2) 回退到 UIA 几何计算
    let taskbar_total_width = taskbar_rect.right - taskbar_rect.left;
    if taskbar_total_width <= 0 {
        return false;
    }

    let icons_rect = match find_icons_area(taskbar_hwnd) {
        Some(r) => r,
        None => return false, // 探测失败，默认不居中
    };

    let icons_center = (icons_rect.left + icons_rect.right) / 2;
    let taskbar_center = (taskbar_rect.left + taskbar_rect.right) / 2;

    // 两者中心距离偏差小于1/16，视为居中
    let threshold = taskbar_total_width / 16;
    (icons_center - taskbar_center).abs() < threshold
}

// =====================================================================
//  图标区定位
//  ---------------------------------------------------------------------
//  探测顺序（HWND 优先，UIA 备选）：
//    1. HWND 路径：FindWindowExW ReBarWindow32 → MSTaskSwWClass（微秒级）
//    2. UIA 路径：TaskbarFrame + StartButton，用「Start/Search 左沿」作为图标区左边界
//  =====================================================================

/// UIA 图标区缓存 TTL（毫秒）。500ms 定时器 + 1s 缓存 = 每 2 次定时器才调 1 次 UIA。
const UIA_CACHE_TTL_MS: u64 = 1000;

// UIA 实例（thread_local：IUIAutomation 非 Send+Sync，只能线程本地持有）。
thread_local! {
    static UIA: RefCell<Option<IUIAutomation>> = const { RefCell::new(None) };
}

/// UIA 图标区缓存：(创建时间, rect)。TTL 过期后重新探测。
/// Mutex 而非 thread_local：detect_initial 和 reposition 可能在不同线程调用。
static UIA_ICONS_CACHE: Mutex<Option<(Instant, RECT)>> = Mutex::new(None);

fn get_uia() -> Option<IUIAutomation> {
    UIA.with(|cell| {
        if let Some(uia) = cell.borrow().as_ref() {
            return Some(uia.clone());
        }
        let uia: IUIAutomation = unsafe {
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?
        };
        *cell.borrow_mut() = Some(uia.clone());
        Some(uia)
    })
}

/// 清空 UIA 图标区缓存。任务栏位置变化（WM_TASKBAR_LOCATION_CHANGED）时调用，
/// 强制下次 find_icons_area 重新探测。
pub fn invalidate_uia_cache() {
    *UIA_ICONS_CACHE.lock().unwrap() = None;
}

/// 用 UIA 找 TaskbarFrame 元素及其 Start/Search 按钮，计算图标区 rect。
///
/// ★ 关键修正：不能直接用 TaskbarFrame 的 BoundingRectangle！
///   TaskbarFrame 包含 Start 按钮 + Search + 应用图标区，其 left ≈ 屏幕左边。
///   直接用会导致 x = left - window_width - gap < 0，越界到任务栏最左。
///
/// 正确做法：
///   1. 找 TaskbarFrame（整个图标条）
///   2. 在 TaskbarFrame 下找 StartButton / SearchButton（TreeScope_Descendants）
///   3. rect.left = min(Start.left, Search.left)，即「按钮带左沿」
///      —— 图标区左侧锚点的右沿必须让开这些按钮，而不是 StartButton.right。
///   4. 若都找不到 → 返回 None（探测失败，绝不伪造 TaskbarFrame.left）
fn find_icons_area_uia(taskbar_hwnd: HWND) -> Option<RECT> {
    let uia = get_uia()?;
    unsafe {
        let root = uia.ElementFromHandle(taskbar_hwnd).ok()?;

        // 1. 找 TaskbarFrame（整个图标条：Start + Search + 应用图标）
        let var_tf = VARIANT::from(BSTR::from("TaskbarFrame"));
        let cond_tf = uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &var_tf).ok()?;
        let taskbar_frame = root.FindFirst(TreeScope_Descendants, &cond_tf).ok()?;
        let tf_rect = taskbar_frame.CurrentBoundingRectangle().ok()?;

        // 2. 找 Start/Search 按钮，取最左的按钮左沿作为锚点右界
        let mut buttons_left: Option<i32> = None;
        for automation_id in ["StartButton", "SearchButton"] {
            let var = VARIANT::from(BSTR::from(automation_id));
            let cond = uia.CreatePropertyCondition(UIA_AutomationIdPropertyId, &var).ok()?;
            if let Ok(button) = root.FindFirst(TreeScope_Descendants, &cond) {
                if let Ok(rect) = button.CurrentBoundingRectangle() {
                    buttons_left = Some(buttons_left.map_or(rect.left, |l: i32| l.min(rect.left)));
                }
            }
        }

        // 找不到 Start/Search 时不能伪造 rect：TaskbarFrame.left ≈ 屏幕左边，
        // 据此算出的可用区是 0 宽，会把「居中组左侧」误判成「没有空间」而隐藏。
        // 返回 None 交给上层按「探测失败」处理（有历史几何则保持现状）。
        let left = buttons_left?;

        Some(RECT {
            left,
            top: tf_rect.top,
            right: tf_rect.right,
            bottom: tf_rect.bottom,
        })
    }
}

/// 找到"应用图标区"的屏幕坐标。
///
/// 探测顺序（HWND 优先，UIA 备选）：
///   1. HWND 路径：FindWindowExW ReBarWindow32 → MSTaskSwWClass（微秒级，主路径）
///   2. UIA 路径：TaskbarFrame + StartButton（带 1s TTL 缓存，备选）
///
/// 两条路径都失败返回 None，调用方回退到托盘侧可用区。
pub fn find_icons_area(taskbar_hwnd: HWND) -> Option<RECT> {
    find_icons_area_with_source(taskbar_hwnd).map(|(rect, _)| rect)
}

/// 与 `find_icons_area` 相同，同时返回探测来源（供 [anchor] 调试日志使用）。
pub fn find_icons_area_with_source(taskbar_hwnd: HWND) -> Option<(RECT, &'static str)> {
    // 1. HWND 路径（主路径，修改前已验证可用）
    if let Some(rect) = find_icons_area_hwnd(taskbar_hwnd) {
        return Some((rect, "HWND:MSTaskSwWClass"));
    }

    // 2. UIA 路径（备选，带 TTL 缓存）
    {
        let cache = UIA_ICONS_CACHE.lock().unwrap();
        if let Some((ts, rect)) = *cache {
            if (ts.elapsed().as_millis() as u64) < UIA_CACHE_TTL_MS {
                return Some((rect, "UIA:cache"));
            }
        }
    }
    if let Some(rect) = find_icons_area_uia(taskbar_hwnd) {
        *UIA_ICONS_CACHE.lock().unwrap() = Some((Instant::now(), rect));
        return Some((rect, "UIA:Start/SearchButton"));
    }

    None
}

/// HWND 路径：Shell_TrayWnd → ReBarWindow32 → MSTaskSwWClass
///
/// 适用：Win10、旧版 Win11、装了 StartAllBack 等第三方工具的 Win11。
/// MSTaskSwWClass 的 rect 是"应用图标区"的精确边界（不含 Start 按钮）。
fn find_icons_area_hwnd(taskbar_hwnd: HWND) -> Option<RECT> {
    unsafe {
        let rebar = FindWindowExW(taskbar_hwnd, None, w!("ReBarWindow32"), None);
        if rebar.0 == 0 {
            return None;
        }
        let task_sw = FindWindowExW(rebar, None, w!("MSTaskSwWClass"), None);
        if task_sw.0 == 0 {
            return None;
        }
        let mut rect = RECT::default();
        let _ = GetWindowRect(task_sw, &mut rect);
        Some(rect)
    }
}
