// =====================================================================
//  mic_camera_monitor/src/monitor.rs
//  ---------------------------------------------------------------------
//  通过 Windows CapabilityAccessManager 注册表检测摄像头/麦克风占用。
//
//  检测原理：
//   HKCU\Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\
//       ConsentStore\{camera,microphone}
//
//   每个应用在该节点下有一个子键，键值 LastUsedTimeStop (FILETIME, u64)：
//     - 0          = 正在使用
//     - 非 0 时间戳 = 上次停止使用时间
//
//   子键命名规则：
//     - 直接子键：UWP / Packaged 应用，名为 PackageFamilyName
//       (如 Microsoft.WindowsCamera_8wekyb3d8bbwe)
//     - NonPackaged 子键：Win32 应用的容器
//       其下的子键名是路径（# 替代 \，如 C:#Users#...#chrome.exe）
// =====================================================================

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
};

// ==================== 设备类型 ====================

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DeviceKind {
    Camera,
    Microphone,
}

impl DeviceKind {
    pub fn label(self) -> String {
        match self {
            DeviceKind::Camera => crate::tr("device.camera"),
            DeviceKind::Microphone => crate::tr("device.microphone"),
        }
    }
}

// ==================== 扫描入口 ====================

const CONSENT_STORE_BASE: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore";

/// 扫描指定类型设备当前被占用的应用列表。
/// `consent_kind` 取 "camera" 或 "microphone"。
pub fn scan_active_apps(consent_kind: &str) -> Vec<String> {
    let path = format!("{}\\{}", CONSENT_STORE_BASE, consent_kind);
    let path_w = to_wide(&path);

    let mut active = Vec::new();
    unsafe {
        let mut hroot = HKEY::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(path_w.as_ptr()),
            0,
            KEY_READ,
            &mut hroot,
        );
        if status.is_err() {
            return active;
        }
        let _guard = RegKeyGuard(hroot);

        // 枚举 ConsentStore\<kind> 下的直接子键
        for subkey in enumerate_subkeys(hroot) {
            if subkey == "NonPackaged" {
                // Win32 应用容器：进一步枚举其下的子键
                if let Some(hsub) = open_subkey(hroot, &subkey) {
                    let _sub_guard = RegKeyGuard(hsub);
                    for app in enumerate_subkeys(hsub) {
                        if is_currently_used(hsub, &app) {
                            let process = normalize_process_name(&app);
                            if !process.is_empty() {
                                active.push(process);
                            }
                        }
                    }
                }
            } else {
                // Packaged 应用，直接读 LastUsedTimeStop
                if is_currently_used(hroot, &subkey) {
                    let process = normalize_process_name(&subkey);
                    if !process.is_empty() {
                        active.push(process);
                    }
                }
            }
        }
    }
    active
}

// ==================== 注册表辅助 ====================

/// 字符串 → UTF-16 + NUL 结尾（注册表 PCWSTR 需要的格式）
fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 枚举指定 key 下的所有子键名
unsafe fn enumerate_subkeys(hkey: HKEY) -> Vec<String> {
    let mut subkeys = Vec::new();
    let mut index = 0u32;
    loop {
        let mut name = [0u16; 260];
        let mut name_len: u32 = name.len() as u32;
        let status = unsafe {
            RegEnumKeyExW(
                hkey,
                index,
                PWSTR(name.as_mut_ptr()),
                &mut name_len,
                None,
                PWSTR::null(),
                None,
                None,
            )
        };
        if status.is_err() {
            break;
        }
        subkeys.push(String::from_utf16_lossy(&name[..name_len as usize]));
        index += 1;
    }
    subkeys
}

/// 打开 parent 下的子键，失败返回 None
unsafe fn open_subkey(parent: HKEY, name: &str) -> Option<HKEY> {
    let name_w = to_wide(name);
    let mut hsub = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(parent, PCWSTR(name_w.as_ptr()), 0, KEY_READ, &mut hsub)
    };
    if status.is_err() {
        None
    } else {
        Some(hsub)
    }
}

/// 读取子键的 LastUsedTimeStop，值为 0 表示当前正在使用
unsafe fn is_currently_used(parent: HKEY, subkey: &str) -> bool {
    let Some(hsub) = (unsafe { open_subkey(parent, subkey) }) else {
        return false;
    };
    let _guard = RegKeyGuard(hsub);

    let value_name = to_wide("LastUsedTimeStop");
    let mut value: u64 = 0;
    let mut buf_len: u32 = std::mem::size_of::<u64>() as u32;
    let status = unsafe {
        RegQueryValueExW(
            hsub,
            PCWSTR(value_name.as_ptr()),
            None,
            None,
            Some(&mut value as *mut u64 as *mut u8),
            Some(&mut buf_len),
        )
    };
    status.is_ok() && value == 0
}

/// 把注册表子键名规范化为用户可读的进程名
///   "Microsoft.WindowsCamera_8wekyb3d8bbwe" → "WindowsCamera"
///   "C:#Users#Creat#...#chrome.exe"          → "chrome.exe"
fn normalize_process_name(name: &str) -> String {
    if name.contains('#') {
        // Win32 应用：子键名是路径（# 替代 \），取 basename
        let normalized = name.replace('#', "\\");
        normalized
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(&normalized)
            .to_string()
    } else if name.contains('_') {
        // Packaged 应用：PackageFamilyName = <FullName>_<PublisherId>
        // <FullName> = <Publisher>.<App>（如 Microsoft.WindowsCamera）
        // 取 <FullName> 的最后一段作为应用名
        let base = name.split('_').next().unwrap_or(name);
        base.split('.').last().unwrap_or(base).to_string()
    } else {
        name.to_string()
    }
}

/// RAII 包装：drop 时关闭句柄，保证无论函数从哪条路径返回都不泄漏
struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        let _ = unsafe { RegCloseKey(self.0) };
    }
}
