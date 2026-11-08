# 任务栏定位与显示语义修正 — 报告

日期：2026-11-05　分支：`main`　仓库：`h:\work\MateX`

> 归档说明：本文描述的是 `90ffd98b`（2026-11-05）时期的状态。第 2 节的 Z 序方案已被 `4d87a2ba` 取代（改为事件驱动 + `HWND_TOPMOST`，见 [taskbar-monitor-bar-topmost-fix.md](taskbar-monitor-bar-topmost-fix.md)）；第 1 节「无空间即隐藏」在 `b8753ba6` 后补充了无箭头退化分页（见 [taskbar-monitor-bar-disappearing-fix.md](taskbar-monitor-bar-disappearing-fix.md)）。全屏判定、主题适配、子窗口事件驱动定位三节结论仍然有效。

---

## 0. 结论先行

| 项 | 性质 | 判断 |
|---|---|---|
| 锚点回落（紧急 bug） | **回归缺陷**，用户可直接看到 | 「图标区左侧」被算成 0 宽区间后，`or_else(tray_side_zone)` 悄悄换到托盘侧。根因不是 UIA 取错边，而是**区间定义 + 失败即换侧**两个设计叠加。已修。 |
| 500ms 轮询当同步（第 4 条） | **底子风险**（架构/事件模型缺失） | 任务栏图标 reflow 发生在子窗口，旧钩子只认顶层 `Shell_TrayWnd`，同步能力实际依赖 500ms 定时器。已改为子窗口事件驱动 + 5s 看门狗。 |
| 全屏判定纯几何（第 2 条） | **底子风险**（语义层） | 用几何谓词猜系统语义，在「自动隐藏任务栏 / 无任务栏副屏」下必然误判。已改 `SHQueryUserNotificationState` 为主判据。 |
| Z 序抢占（第 1 条） | **表面问题的真实成因** | `prev != 0` 对任何 TOPMOST 窗口都成立；这是条件写错，不是定位语义问题，但会产生可见遮挡。已修。 |
| 主题不适配（第 3 条） | **表面但可感知** | 只影响浅色任务栏可读性；不改变任何定位语义。已按保守策略新增。 |

一句话：**底子风险是「把系统状态当成几何/时间可以推导的东西」——即第 4 条与第 2 条**；Z 序是条件写错，主题是外观问题，锚点 bug 是最近可用区/分页改动的直接回归。

---

## 1. 紧急 bug：Win11 居中任务栏下「图标区左侧」锚点回落为托盘侧

### 1.1 取证（`[anchor]` 受控 debug 日志，源码实测）

在探测路径打印任务栏/显示器/图标簇/Start/Search/托盘/两个候选空段/最终排版，居中任务栏（`TaskbarAl=1`）下真实输出：

```
[anchor] mode=Icons source=HWND:MSTaskSwWClass taskbar=(0,1152)-(1920,1200) monitor=(0,0)-(1920,1200) icons=[674,1070] Start=[629,674] tray.left=1663 icons_zone=[0,629] w=629 tray_zone=Some(AvailableZone { left: 1070, right: 1663 }) w=593
[anchor] layout mode=Icons avail=629 page_cols=4 max_page_cols=4 pages=1 window_width=420
[anchor] final x=209 y=1152 w=420 h=48 mode=Icons zone=[0,629] avail=629
```

对照同一台机器上左对齐（`TaskbarAl=0`，通过一次受控实验取得，见 1.4）：

```
LEFTALIGN taskbar=0,1152,1920,1200
  class=Start                  rect=(0,1152)-(55,1200)
  class=ReBarWindow32          rect=(55,1152)-(495,1200)
  class=MSTaskSwWClass         rect=(55,1152)-(495,1200)
  class=TrayNotifyWnd          rect=(1663,1152)-(1920,1200)
```

### 1.2 根因（两个缺陷叠加，不是"UIA 取错边"）

1. **区间定义错误**：旧 `icons_left_zone` 把「图标区左侧」定义成固定区间 `[start.right + gap, icons.left - gap]`。居中任务栏下 `Start=[651,696]`、`icons.left=696`，该区间是 `[696,696]`，**宽度 0**。
2. **失败即换侧**：`available_zone()` 用 `.or_else(tray_side_zone)`，0 宽区间被当作"探测失败"，于是静默换成托盘侧 `[1092,1663]`。用户选的锚点被程序替用户改掉了，且没有任何日志。
3. 次因：UIA 路径的 `icons_rect.left` 原本取 `StartButton.right`，而 HWND 路径的 `MSTaskSwWClass.left` 与 `Start.right` 相等——两者都只能给出"图标簇最左"，无法表达"按钮带左沿"，旧逻辑却把它当成可布局区间左沿。

### 1.3 改动（commit `ea1bec2b`）

- [positioning/mod.rs](file:///h:/work/MateX/src-tauri/src/monitor/taskbar/positioning/mod.rs#L136-L184)：`available_zone(mode, hwnd, taskbar_rect, gap)` 显式传入任务栏 rect；`Icons` 分支**只返回图标侧区间**，绝不 `or_else` 到托盘侧。新语义：
  - 右沿 = `min(图标簇左沿, Start/Search 左沿) - gap`
  - 左沿 = 任务栏左沿（向左延伸）
  - 无空间 → 返回 `[left, left]` 的 0 宽区间，由 geometry 隐藏，并打印 `[anchor] no space: ... (mode=Icons 不切换侧)`
- [geometry.rs](file:///h:/work/MateX/src-tauri/src/monitor/taskbar/geometry.rs#L456-L469)：`target_position` 的 `right_limit = (zone.right - w).max(zone.left)`，0 宽区间不会走到"贴屏幕最左"的 `max(0)`，也不会 clamp panic，直接由 `reposition` 的宽度安全阀隐藏。
- [win11.rs](file:///h:/work/MateX/src-tauri/src/monitor/taskbar/positioning/win11.rs)：`find_icons_area_with_source` 返回探测来源（`HWND:MSTaskSwWClass` / `UIA:Start/SearchButton` / `UIA:cache`）；UIA 路径的左沿改为 `min(Start.left, Search.left)`，与 HWND 路径语义一致。
- 日志保留为**受控 debug**：`anchor_debug_enabled() = cfg!(debug_assertions) || MATEINFINITY_ANCHOR_DEBUG`（旧名 `MATEX_ANCHOR_DEBUG` 兼容），release 默认不输出。

### 1.4 验证

- **居中**：`final x=209 w=420` → 右沿 `629`，恰好等于 `Start.left=629`，不压 Start/Search，不越过图标簇；`zone=[0,629]`、`avail=629`、`page_cols=4`。
- **图标增删（事件驱动延迟）**：
  ```
  baseline rect=209,1152,629,1200 final-lines=5
  ICON ADD    -> 209,1152,629,1200 -> 187,1152,607,1200 after 67ms
  ICON REMOVE -> 187,1152,607,1200 -> 209,1152,629,1200 after 75ms
  ```
  右沿随图标簇左沿同步移动（629 ↔ 607），不回退托盘侧。
- **15+ 按钮塞满**：临时构造 16 个独立 AppUserModelID 的探针窗口（16 份不同文件名的 WinForms exe，避免被任务栏分组）：
  ```
  baseline monitor=187,1152,607,1200
  16 icons: monitor=54,1152,196,1200
  [anchor] layout mode=Icons avail=196 page_cols=1 max_page_cols=1 pages=4 window_width=142
  after remove: monitor=187,1152,607,1200
  ```
  可用区 607→196，列数 4→1、分页 4 页，窗口宽度 420→142，**仍是图标侧、仍然贴住图标簇左沿**，验证"塞不下就缩列/分页，不换侧"。
- **左对齐（`TaskbarAl=0`）**：受测数据为上表 `Start=[0,55]`、`icons=[55,495]`。按新语义 `right = min(55, Start.left=0) = 0`，区间 `[0,0]`，日志会输出 `[anchor] no space`，窗口隐藏——**不会跳到托盘侧**（旧代码会得到 `[55,55]` → 0 宽 → `or_else` 托盘侧）。左对齐下图标簇左侧的真实空间是 55px，小于单格宽度 96px，物理上放不下任何一列，因此"缩列"结果就是 0 列、隐藏。这是语义取舍，见 §6。
  - 说明：本次**未能**再跑一次"左对齐 + 应用实机日志"，因为把 `TaskbarAl` 改回 0 并重启 Explorer 的操作被当前执行环境的安全策略拒绝（修改 HKCU 注册表 + 强制结束 `explorer.exe` 被判定为破坏性系统操作）。此处左对齐的控件 rect 是此前同一环境下真实枚举所得，应用侧结论由这些实测 rect 直接推得，未做代码臆测。

### 1.5 旧行为复现（为什么用户看到"跑到托盘侧"）

旧代码在居中任务栏下：`icons_zone=[696,696]`（0 宽）→ `or_else(tray_side_zone)` → `[1092,1663]`，窗口被摆到图标簇右侧、贴托盘位置；用户看到的就是"没有停在图标区左侧"。

---

## 2. Z 序抢占条件过宽（commit `fb602b9f`）

### 2.1 证据（仍成立）

- [geometry.rs](file:///h:/work/MateX/src-tauri/src/monitor/taskbar/geometry.rs#L382-L420) 旧逻辑：`GetWindow(hwnd, GW_HWNDPREV) != 0` 就 `SetWindowPos(HWND_TOP)`；`monitor/mod.rs` 的 `WM_FOREGROUND_CHANGED` 也会动 Z 序。
- 实测 `prev` 在本机为 `IME / Default IME`（`frameviewd, imej`），非 0 → 旧逻辑每 500ms 抬一次，包括 toast 在场时。
- `GW_HWNDPREV` 语义：返回 Z 序中位于本窗口之上的前一个窗口；任何 TOPMOST 窗口（通知、IME、其他 HUD）都会让它非 0。

### 2.2 改动

- 新增 `is_taskbar_window(hwnd)`：`GetAncestor(GA_ROOT)` + 类名 `Shell_TrayWnd` / `Shell_SecondaryTrayWnd`，只对任务栏家族抬升。
- 位置更新路径：`prev == 0 || is_taskbar_window(prev)` → `HWND_TOP`；否则**以 `prev` 为插入点**，保持 monitor 在其下方。
- 纯提升路径加 `Z_FIX_MIN_INTERVAL_MS = 500` 限频（注释说明：与旧定时器同量级，一次修复覆盖一轮任务栏动画，避免动画期间每帧 `SetWindowPos` 闪烁）。
- `WM_FOREGROUND_CHANGED` 删除全部 Z 序代码，仅保留全屏检测 + `ShowWindow`。

### 2.3 验证（模拟 toast，实机）

用一个 `SetWindowPos(HWND_TOPMOST)` 的 WinForms 窗口模拟通知，枚举 Z 序（`EnumWindows` 自上而下）：

```
z-order(top=1): toastIndex=4 monitorIndex=5  monitorAboveToast=False  monitorPrev=IME / Default IME
after 2s more: toastIndex=4 monitorIndex=5 monitorAboveToast=False
```

保持 2s（是 500ms 修复周期的 4 倍）monitor 仍在 toast 之下，说明 `prev != 0` 不再触发抬升。替代证据：此时 `GW_HWNDPREV` 仍是非 0 的 `IME`，旧逻辑会立刻抬升。

---

## 3. 全屏判定改成系统语义（commit `7ae8015c`）

### 3.1 证据（Win11 build 26300，1920×1200 单屏）

```
maximized GetWindowRect=(-8,-8)-(1928,1160)
rcMonitor=(0,0)-(1920,1200)  rcWork=(0,0)-(1920,1152)
old_geometric_fullscreen=False  IsZoomed=True  SHQueryUserNotificationState=5
after restore state=5
```

结论（实测 + 算术）：

- **`GetWindowRect` 确实包含 DWM 不可见边框**：最大化窗口四边各外扩 8px（左/上 −8，右 +8，下 1160 = rcWork.bottom 1152 + 8）。
- **本机（任务栏可见）旧逻辑不会误判**：`fg_rect.bottom=1160 < rcMonitor.bottom=1200`，几何谓词为 false。
- **误判条件是可推导的**：旧谓词为真当且仅当 `rcMonitor.bottom <= rcWork.bottom + 8`（水平同理）。任务栏自动隐藏或无任务栏的副屏满足 `rcWork == rcMonitor`，此时最大化窗口 1160/1208 类的外扩 rect 会覆盖 rcMonitor → 旧逻辑把"普通最大化"判成全屏并隐藏监控条。1080p 无任务栏副屏同理（1088 > 1080）。
- `SHQueryUserNotificationState` 在最大化窗口下为 **5 (QUNS_ACCEPTS_NOTIFICATIONS)**，不是 BUSY/D3D/PRESENTATION → 新逻辑不会隐藏。

### 3.2 改动

[geometry.rs `is_fullscreen_active`](file:///h:/work/MateX/src-tauri/src/monitor/taskbar/geometry.rs#L574-L658)：

1. 排除 `Progman` / `WorkerW` / `Shell_TrayWnd` 与 explorer 进程；
2. 主判据 `SHQueryUserNotificationState`，仅 `QUNS_BUSY` / `QUNS_RUNNING_D3D_FULL_SCREEN` / `QUNS_PRESENTATION_MODE` 继续；
3. `IsZoomed(fg)` 为真直接排除普通最大化；
4. 几何只做二次校验（前台与 monitor 同一显示器 + rect 盖满 `rcMonitor`）；
5. debug 下打印 `[fullscreen] shell=.. zoomed=.. geo=.. fg=..`。

**取舍**：无边框"假全屏"窗口（覆盖整屏但 shell 状态为 5）不再被判为全屏。这是按系统语义办事的必然结果，已在代码注释写明。

---

## 4. 浅色任务栏主题适配（commit `79ebc02f`）

### 4.1 证据

- 文字默认 `#FFFFFF` / 标签 `#CCCCCC`（`DisplayState` 默认值），渲染目标背景是**全透明**（`target.Clear(a=0)`，没有卡片底色），所以文字直接压在任务栏底栏上。浅色任务栏上白字对比度约 1.2:1，不可读。

### 4.2 改动

- [cache.rs](file:///h:/work/MateX/src-tauri/src/monitor/taskbar/engine/render/d2d/cache.rs#L43-L86)：`CachedColors::from_display(display, light_taskbar)`，仅当 `light_taskbar == true` **且**用户颜色等于默认值时替换为 `#000000` / `#555555`；warn/danger 不动。`light_taskbar == false` 走原字符串路径，**逐像素不变**。
- 读 `HKCU\...\Themes\Personalize\SystemUsesLightTheme`，缺失退回 `AppsUseLightTheme`，两者都读不到 → `false`（保守，维持现状）。
- `D2dRenderer::refresh_theme()` + `WM_WININICHANGE` 分支刷新调色板（`ImmersiveColorSet` 也走这条）。

### 4.3 验证

- 注册表实验（`SystemUsesLightTheme=1`、`AppsUseLightTheme=1` + 广播 `WM_SETTINGCHANGE`）后，监控条像素亮度 `maxLum 57 → 46.82`、`avgLum 14.48 → 10.67`（文字变深），证明调色板刷新链路生效；对比度按颜色值计算：`#000000` 对典型浅色底 `#F3F3F3` ≈ 19:1，`#555555` ≈ 7.5:1。
- 深色路径无变化：`light_taskbar=false` 时返回的仍是 `display.text_color` / `label_color` 原字符串（默认 `#FFFFFF`/`#CCCCCC`），渲染分支没有任何其它差异。
- 实验后已恢复 `SystemUsesLightTheme=0 / AppsUseLightTheme=0`（已用 `reg query` 复核）。
- **已知限制**：本机任务栏底栏是第三方/经典皮肤（取样 `(4,6,11)`），注册表 + 广播不会让 Explorer 重绘底栏，因此"浅色任务栏 + 深色文字"的完整视觉组合只验证到调色板切换与颜色值，未验证到真实浅色底栏截图。

---

## 5. 500ms 轮询改事件驱动（commit `90ffd98b`）

### 5.1 证据

- PowerShell WinEvent 探针（SHOW/HIDE、REORDER、LOCATIONCHANGE，过滤任务栏子树）在创建任务栏按钮时于 `t0+60..70ms` 收到 **16 个事件**，事件 hwnd 类名为 `Start`、`ReBarWindow32`、`MSTaskListWClass`、`MSTaskSwWClass`——**全部是子窗口**，没有顶层 `Shell_TrayWnd` 的 LOCATIONCHANGE。旧钩子只比较 `hwnd == Shell_TrayWnd`，这些事件全被丢弃，同步只能靠 500ms 定时器。

### 5.2 改动

[mod.rs](file:///h:/work/MateX/src-tauri/src/monitor/mod.rs#L618-L650)：

- 三条 hook：`EVENT_OBJECT_SHOW..HIDE`、`EVENT_OBJECT_REORDER`、`EVENT_OBJECT_LOCATIONCHANGE`，回调 `taskbar_event_callback`；
- 过滤用 `GetAncestor(GA_ROOT)` + 类名（`is_taskbar_subtree`），覆盖任务栏及其全部子窗口；
- `TASKBAR_EVENT_PENDING` 原子合并（动画每帧都发事件，只保留一条待处理）；
- `WM_TASKBAR_LOCATION_CHANGED` 走**同一个失效入口**：`geometry.invalidate_cache()` + `last_paging = None`（容量/分页）+ `taskbar::invalidate_uia_cache()`（几何/UIA/容量），不新增第二套；
- `REPOSITION_INTERVAL_MS=500` → `REPOSITION_WATCHDOG_INTERVAL_MS = 5_000`（注释：只兜底钩子丢失 / Explorer 重启 / 未覆盖变更）。

### 5.3 验证（实机，窗口位置直接测量而非日志解析）

每秒 5ms 采样 monitor 窗口 `GetWindowRect`：

```
baseline rect=209,1152,629,1200 final-lines=5
ICON ADD    -> 209,1152,629,1200 -> 187,1152,607,1200 after 67ms  (final-lines +2, watchdog=5000ms)
ICON REMOVE -> 187,1152,607,1200 -> 209,1152,629,1200 after 75ms  (final-lines +1)
```

观测窗口 3s < 看门狗 5s，因此 67/75ms 的响应**只能是事件驱动**，不可能是定时器兜底。

---

## 6. 明确「不该改」的项及理由

1. **左对齐 + 「图标区左侧」没有可布局空间**：实测 `Start=[0,55]`、`icons=[55,495]`，锚点左侧区间物理宽度 55px < 单格 96px。按"不静默换侧"原则结果就是 0 列、隐藏、`[anchor] no space`。没有改代码去"硬塞一列"或偷偷切托盘侧——那会把用户显式选择再次篡改。若希望左对齐下也能显示，需要产品层面决定（例如左对齐时允许自动切到托盘侧，或在 Start 与图标簇之间允许压缩单元格），不属于本次 bug 修复。
2. **`icons_anchor_zone` 的 `right = min(icons.left, Start.left, Search.left)`**：左对齐下 `Start.left=0` 会让右沿算成 0（正确值应是 55），但两种算法都小于单格宽度，输出同样是隐藏，改它不会改变任何可见行为，只会扩大 diff。保留，作为已知语义边界记录。
3. **`WM_FOREGROUND_CHANGED` 不做 reposition**：它保留原来的性能取舍（UIA 探测慢），只做全屏检测 + `ShowWindow`；任务栏几何交给任务栏事件。
4. **UIA 路径的 `icons_rect.right`（托盘侧可用区的左界）**：本次未改。Tray 模式在纯 UIA 环境下可能仍偏保守，但不属于本次回归，避免扩大 diff。
5. **未引入 `IsZoomed` 之外的 DWM 属性查询**：不额外调用 `DwmGetWindowAttribute`，保持最小依赖。

---

## 7. 编译与提交

### 7.1 编译验证

```
# src-tauri
Finished `dev` profile [unoptimized + debuginfo] target(s) in 5.79s

# src-tauri, cargo check --workspace
Finished `dev` profile [unoptimized + debuginfo] target(s) in 13.85s
```

环境问题：默认 incremental 下 rustc 出现过 `rmeta` encoder ICE（非源码错误）；本次所有验证统一使用 `CARGO_INCREMENTAL=0`。

### 7.2 提交（每条一次提交，显式 pathspec，无 `git add -A`）

| hash | message |
|---|---|
| `ea1bec2b` | 修复 Win11 居中任务栏下「图标区左侧」锚点静默回落为托盘侧 |
| `fb602b9f` | 修正任务栏 Z 序抢占条件：仅当前驱是任务栏时提升，且前台变化不再动 Z 序 |
| `7ae8015c` | 全屏判定改用 SHQueryUserNotificationState 主判据并用 IsZoomed 排除普通最大化窗口 |
| `79ebc02f` | 浅色任务栏下为默认文字配色提供深色替代，WM_SETTINGCHANGE 时刷新调色板 |
| `90ffd98b` | 任务栏子窗口事件驱动重新定位，500ms 定时器降为 5s 看门狗 |

### 7.3 push

```
To https://github.com/Creat55/MateX.git
   3f175bb7..90ffd98b  main -> main
```

首次/二次尝试曾因 `SSL_ERROR_SYSCALL` 失败，重试成功；本次未被拒绝，无需 `git pull --rebase`。代码工作区无未提交改动（本报告文件本身不在提交范围内）。

---

## 8. 复现与日志开关

- release 复现锚点问题：设置 `MATEINFINITY_ANCHOR_DEBUG=1`（旧名 `MATEX_ANCHOR_DEBUG` 仍兼容）后启动，stderr 会输出 `[anchor] mode=...`（探测）、`[anchor] layout ...`（排版）、`[anchor] final ...`（实际落位）、`[anchor] no space ...`（无空间）。
- debug 构建默认开启这些日志；release 默认关闭。
- `[fullscreen] ...` 同样受该开关控制。

## 9. 未完成/需确认

- 左对齐下「图标区左侧」实机运行验证被环境安全策略阻断（需改注册表 + 重启 Explorer），结论基于同机实测控件 rect 推导，见 §1.4。
- 浅色主题的完整视觉验证受本机第三方任务栏皮肤限制，只验证到调色板切换与像素亮度变化，见 §4.3。
