//! 受控文件跟踪日志（排障开关）。
//!
//! 开启方式：设置环境变量 `MATEINFINITY_TRACE=1` 后启动程序（release 也可用），
//! 旧名 `MATE8_TRACE` 仍兼容。
//! 默认关闭：变量不存在或为空 / `0` 时不产生任何 IO，也不影响 stderr 输出。
//!
//! 写入位置：默认 exe 同目录 `monitor-trace.log`（与用户双击的 exe 在一起，
//! 无需控制台即可取回）；可用 `MATEINFINITY_TRACE_FILE=<绝对路径>` 覆盖
//! （旧名 `MATE8_TRACE_FILE` 仍兼容）。
//!
//! 格式：每行
//! `[YYYY-MM-DD HH:MM:SS.mmm] trigger=<来源> <kind> key=<状态键> <detail>`
//! detail 里包含窗口 rect、可见性、Z 序邻居等可判读字段。
//!
//! 限流：同一个 key 只在状态变化时写；状态长期不变时每 60s 写一行心跳，
//! 避免日志本身刷屏或成为负担。日志超过 2MiB 时下次启动自动轮换为 `.old`。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, IsWindow, IsWindowVisible, GA_ROOT, GWL_EXSTYLE, GW_HWNDPREV, WS_EX_TOPMOST,
};

/// 同一状态的心跳间隔：60s 写一行，便于确认「程序还活着、状态没变」。
const HEARTBEAT: Duration = Duration::from_secs(60);
/// 日志文件大小上限：超过则下次启动轮换为 `.old`，避免无限增长。
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct TraceState {
    file: Option<File>,
    path: Option<PathBuf>,
    /// kind → (上次写入时刻, 上次完整 key)。
    /// 按 kind 分别限流：layout / hide / show / probe / state 各自独立，
    /// 否则「layout 与 hide 交替出现」会互相重置去重状态，导致每帧都写两行。
    /// 用 Option 包装是为了让 static 初始化保持 const（HashMap::new 不是 const fn）。
    last: Option<HashMap<String, (Instant, String)>>,
    /// 当前触发来源（由各消息分支在 reposition 前设置）。
    trigger: String,
}

static STATE: Mutex<TraceState> = Mutex::new(TraceState {
    file: None,
    path: None,
    last: None,
    trigger: String::new(),
});

static ENABLED: OnceLock<bool> = OnceLock::new();

/// `MATEINFINITY_TRACE=1` 时才启用（旧名 `MATE8_TRACE` 仍兼容）。
/// 值 `0` / 空视为关闭，与不设置等价。
pub fn enabled() -> bool {
    *ENABLED.get_or_init(|| {
        let v = std::env::var("MATEINFINITY_TRACE")
            .or_else(|_| std::env::var("MATE8_TRACE"));
        match v {
            Ok(v) => {
                let v = v.trim();
                !v.is_empty() && v != "0"
            }
            Err(_) => false,
        }
    })
}

fn log_path() -> PathBuf {
    if let Some(p) = std::env::var_os("MATEINFINITY_TRACE_FILE")
        .or_else(|| std::env::var_os("MATE8_TRACE_FILE"))
    {
        return PathBuf::from(p);
    }
    let dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
    match dir {
        Some(d) => d.join("monitor-trace.log"),
        None => std::env::temp_dir().join("monitor-trace.log"),
    }
}

/// 初始化：确定路径、必要时轮换、写一行启动标记。
pub fn init() {
    if !enabled() {
        return;
    }
    let path = log_path();
    let mut st = STATE.lock().unwrap();
    st.path = Some(path.clone());

    // 轮换：过大就把旧文件改名，避免长期运行后日志无限膨胀。
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > MAX_LOG_BYTES {
            let old = path.with_extension("log.old");
            let _ = std::fs::remove_file(&old);
            let _ = std::fs::rename(&path, old);
        }
    }

    st.file = match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => Some(f),
        Err(e) => {
            eprintln!("[trace] 无法创建 {}: {}", path.display(), e);
            None
        }
    };

    if let Some(f) = st.file.as_mut() {
        let line = format!(
            "{} trigger=startup kind=init detail=pid={} path={}\n",
            timestamp(),
            std::process::id(),
            path.display()
        );
        let _ = f.write_all(line.as_bytes());
    }
}

/// 设置本次调用的触发来源（WinEvent / 定时器 / 消息）。
pub fn set_trigger(trigger: &str) {
    if !enabled() {
        return;
    }
    if let Ok(mut st) = STATE.lock() {
        st.trigger = trigger.to_string();
    }
}

/// 写一行受控日志。`key` 用于限流：同 key 视为同一状态，只在变化或 60s 心跳时写。
pub fn log_change(kind: &str, key: &str, detail: &str) {
    if !enabled() {
        return;
    }
    let mut st = match STATE.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    let now = Instant::now();
    let full_key = format!("{}|{}", kind, key);
    let skip = match st.last.as_ref().and_then(|m| m.get(kind)) {
        Some((ts, k)) => *k == full_key && now.duration_since(*ts) < HEARTBEAT,
        None => false,
    };
    if skip {
        return;
    }
    if st.file.is_none() {
        // init 失败或未调用时补一次打开，避免完全没有日志。
        st.path = Some(log_path());
        st.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(st.path.as_ref().unwrap())
            .ok();
    }
    let trigger = if st.trigger.is_empty() { "unknown" } else { &st.trigger };
    let line = format!("{} trigger={} {} key={} {}\n", timestamp(), trigger, kind, key, detail);
    if let Some(f) = st.file.as_mut() {
        let _ = f.write_all(line.as_bytes());
    }
    // kind 数量固定（layout/hide/show/probe/state），map 不会无限增长。
    st.last.get_or_insert_with(HashMap::new).insert(kind.to_string(), (now, full_key));
}

/// 本地时间戳（毫秒）。
fn timestamp() -> String {
    let t = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond, t.wMilliseconds
    )
}

/// RECT 的可读形式：`(l,t)-(r,b) w×h`。
pub fn rect_str(r: &RECT) -> String {
    format!(
        "({},{})-({},{}) {}x{}",
        r.left,
        r.top,
        r.right,
        r.bottom,
        (r.right - r.left).max(0),
        (r.bottom - r.top).max(0)
    )
}

/// 窗口扩展样式（含 TOPMOST 位），用于确认窗口是否真的在置顶层。
pub fn ex_style(hwnd: HWND) -> (u32, bool) {
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        (ex, ex & WS_EX_TOPMOST.0 != 0)
    }
}

/// 当前前台窗口：根类名 + 标题。用于定位「谁把任务栏置顶了」。
pub fn foreground() -> String {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0 == 0 {
            return "fg=<none>".to_string();
        }
        let mut buf = [0u16; 160];
        let len = GetWindowTextW(fg, &mut buf).max(0) as usize;
        format!(
            "fg={}(hwnd={}) fg.title=\"{}\"",
            class_of(GetAncestor(fg, GA_ROOT)),
            fg.0,
            String::from_utf16_lossy(&buf[..len.min(buf.len())])
        )
    }
}

/// 窗口类名（失败返回 `<none>`）。
pub fn class_of(hwnd: HWND) -> String {
    if hwnd.0 == 0 {
        return "<none>".to_string();
    }
    unsafe {
        let mut buf = [0u16; 128];
        let len = GetClassNameW(hwnd, &mut buf);
        if len == 0 {
            return "<none>".to_string();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

/// 自身是否被压在任务栏之下：沿自身 `GW_HWNDPREV` 链向上找，命中任务栏 HWND 即为真。
///
/// 判据比 `z_snapshot` 的字符串更直接，供事件后的复检线程使用（只做指针比较，
/// 不分配字符串，跟踪关闭时也无任何格式化开销）。
pub fn below_taskbar(hwnd: HWND, taskbar: HWND) -> bool {
    if hwnd.0 == 0 || taskbar.0 == 0 {
        return false;
    }
    unsafe {
        let mut cur = GetWindow(hwnd, GW_HWNDPREV);
        let mut guard = 0;
        // 遍历到链顶为止。上限给大一些：开始菜单 / 输入法 / 缩略图宿主会在
        // 任务栏之上叠若干辅助窗口（实测本机正常态链深 13、被压时任务栏在 6 层之后），
        // 链深随第三方组件变化，64 层不够稳妥时会漏判「已被压住」。
        while cur.0 != 0 && guard < 1024 {
            if cur == taskbar {
                return true;
            }
            cur = GetWindow(cur, GW_HWNDPREV);
            guard += 1;
        }
    }
    false
}

/// 自身窗口状态：IsWindowVisible + 当前 rect + 根类名。
///
/// 用于区分三种「看不见」：
///   - 我们主动 hide：visible=false
///   - 我们 show 了但被遮挡：visible=true 且 Z 前驱不是任务栏（见 z_snapshot）
///   - 窗口/线程没了：IsWindow=false
pub fn self_state(hwnd: HWND) -> String {
    unsafe {
        if !IsWindow(hwnd).as_bool() {
            return "self=gone".to_string();
        }
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        let (ex, topmost) = ex_style(hwnd);
        format!(
            "self.visible={} self.rect={} self.ex=0x{:X} self.topmost={} self.valid=true",
            IsWindowVisible(hwnd).as_bool(),
            rect_str(&r),
            ex,
            topmost
        )
    }
}

/// Z 序快照：任务栏的前驱（= 紧贴任务栏之上的窗口）+ 自身前驱链。
///
/// `above_taskbar=<self>` 表示我们正好压在任务栏上方；
/// 若 `above_taskbar` 是别的窗口而自身也不在链首，说明可能被任务栏/第三方工具盖住。
pub fn z_snapshot(hwnd: HWND, taskbar: HWND) -> String {
    unsafe {
        let above_taskbar = GetWindow(taskbar, GW_HWNDPREV);
        let mut chain: Vec<String> = Vec::new();
        let mut cur = GetWindow(hwnd, GW_HWNDPREV);
        let mut guard = 0;
        while cur.0 != 0 && guard < 6 {
            let cls = class_of(cur);
            let root = GetAncestor(cur, GA_ROOT);
            let root_cls = class_of(root);
            if cls == root_cls {
                chain.push(cls);
            } else {
                chain.push(format!("{}(root={})", cls, root_cls));
            }
            cur = GetWindow(cur, GW_HWNDPREV);
            guard += 1;
        }
        format!(
            "z.above_taskbar={}(hwnd={}) {} z.self_prev=[{}]",
            class_of(above_taskbar),
            above_taskbar.0,
            foreground(),
            chain.join(", ")
        )
    }
}
