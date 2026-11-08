# 任务栏监控条丢失置顶修复报告

提交：`4d87a2ba` `fix: 任务栏被激活后监控条丢失置顶，改为事件驱动即时重设 HWND_TOPMOST`（已 push `origin/main`）

---

## 0. 结论先行

**根因是 Z 序，不是 TranslucentTB 的合成层。**

点开始菜单 / 点任务栏按钮 / Alt-Tab 时，`Shell_TrayWnd` 自己成为前台窗口（日志实测 `fg=Shell_TrayWnd`），系统把**被激活的置顶窗口**抬到 TOPMOST band 的顶端。我们的窗口虽然有 `WS_EX_TOPMOST`，但该样式只保证「在置顶层内」，**不保证在层顶**——band 内的相对顺序会随激活刷新，于是监控条被压到任务栏之下。TranslucentTB 把任务栏底板做成半透明，视觉上就成了「隔着一层灰膜」。

而**当时没有任何即时恢复路径**：前台事件的处理分支被明确写着「这里不再动 Z 序」，任务栏子树钩子又收不到开始菜单的事件（Start 视觉窗是任务栏的 owned Xaml island，不在任务栏子树里），所以唯一的救命稻草是 **5s 的兜底看门狗**——这就是用户体感的「卡一下，等心跳才回来」。

### 0.1 对用户初判的逐条核对

| 初判 | 结论 | 证据 |
|---|---|---|
| 创建窗口时没设 `WS_EX_TOPMOST` | **不成立**。早就是置顶窗口 | 日志 `self.ex=0x8080088`，含 `0x8`（`WS_EX_TOPMOST`），`self.topmost=true` |
| zfix 用 `GetWindow(GW_HWNDPREV)` 邻接判断 | **成立**（原实现是 `above_taskbar_insert`，拿「任务栏的前驱窗口」做插入点） | 旧代码见 `geometry.rs` 删除段 |
| zfix 周期 8s | **不成立**，实际 **5s** | `REPOSITION_WATCHDOG_INTERVAL_MS = 5_000` |
| `hWndInsertAfter` 是 `HWND_TOPMOST` / `HWND_TOP` | **都不是**，原先传的是「任务栏前驱窗口」的 HWND | 同上 |
| 调用带 `SWP_NOACTIVATE` | **成立**（原有） | 同上 |
| 拦 `WM_WINDOWPOSCHANGING` 防别人改我们 | **没有**（本轮也没有加，理由见第 5 节） | — |

补充：用户判断「等心跳才恢复说明没有即时路径」**完全正确**，这正是本轮要补的那条路径。

---

## 1. 取证（`MATEINFINITY_TRACE=1`，旧名 `MATE8_TRACE`）

日志文件：exe 同目录 `monitor-trace.log`。本轮新增了 `self.ex` / `self.topmost` / 前台窗口类名+标题 / `zfix_total` 累计次数。

### 1.1 启动后的正常态

```
18:40:43.069 trigger=scheduler:wake show key=x=761 y=2088 w=630 h=72 reason=reposition zfix_total=1
  ... self.visible=true self.rect=(761,2088)-(1391,2160) 630x72
  self.ex=0x8080088 self.topmost=true self.valid=true
  z.above_taskbar=ThumbnailDeviceHelperWnd(hwnd=20710988)
  fg=CASCADIA_HOSTING_WINDOW_CLASS(hwnd=1250298) fg.title="...mate8.exe"
```

`0x8080088 = WS_EX_LAYERED(0x80000) | WS_EX_TOOLWINDOW(0x80) | WS_EX_TOPMOST(0x8) | ...`，确认**一直就是置顶窗口**。

### 1.2 复现一：点「开始」按钮（3 次开/关）

```
18:40:50.632 trigger=winevent:foreground zfix key=reason=event taskbar=1314724 n=4
  reason=event target=HWND_TOPMOST zfix_total=4
  before=[z.above_taskbar=ThumbnailDeviceHelperWnd(hwnd=20710988)
          fg=Shell_TrayWnd(hwnd=1314724) fg.title="" ...]
  after =[...（同上）...]
  self.visible=true self.rect=(728,2088)-(1358,2160) 630x72 self.ex=0x8080088 self.topmost=true
18:40:52.023 trigger=winevent:foreground zfix key=... n=5 reason=event target=HWND_TOPMOST zfix_total=5
  ... fg=CASCADIA_HOSTING_WINDOW_CLASS(hwnd=1250298) ...   ← 关闭开始菜单，焦点回到应用
```

**关键一行是 `fg=Shell_TrayWnd(hwnd=1314724)`**：点开始按钮的那一瞬间，前台窗口就是任务栏自己。这就是「谁把我们的 Z 序压下去」的直接答案——不是第三方工具，不是 Translucency，就是任务栏被激活这件事本身。同一条事件里我们立刻执行了 `SetWindowPos(HWND_TOPMOST)`（`zfix_total` 2→4），**延迟为 0（同一毫秒）**。

两次开/关分别落在 `18:40:50.632`（`n=4`）与 `18:40:53.299`（`n=7`，`fg=Shell_TrayWnd`），第三次在 `18:40:54.609`（`n=8`，`fg=ForegroundStaging`）。

### 1.3 复现二：Alt-Tab 切窗口

```
18:40:54.609 trigger=winevent:foreground zfix key=... n=8
  reason=event target=HWND_TOPMOST zfix_total=8
  before=[... fg=ForegroundStaging(hwnd=197510) fg.title="" ...]
18:40:55.654 n=9 / 18:40:56.714 n=10 / 18:40:57.766 n=11   ← 三次 Alt-Tab，每次一条
```

Alt-Tab 的前台是 `ForegroundStaging`（Alt-Tab 的 staging 窗口，同样由 Explorer 拥有），也是一种「任务栏一片」的激活。每次切换都即时触发一次置顶，`zfix_total` 单调递增，间隔约 1s。

### 1.4 快速切换 20 次

阶段 C 在 4.1s 内连按 20 次 Alt-Tab：

```
18:40:57.970 n=12 … 18:41:01.687 n=30
```

`zfix_total` 从 12 增长到 30，即 **20 次切换触发 18 次置顶**（两次被 120ms 限频吸收）。调用频率跟随切换节奏（约 200ms/次），没有洪泛、没有在同一毫秒重复调用。

### 1.5 调用确实改变了 Z 序的直接证据

上一次采样里出现过 `before` 与 `after` 不同的样本：

```
18:38:33.608 zfix key=... n=2
  before z.self_prev=[IME, Chrome_WidgetWin_1, IME, MSCTFIME UI, ThumbnailDeviceHelperWnd, ThumbnailDeviceHelperWnd]
  after  z.self_prev=[IME, ThumbnailDeviceHelperWnd, ThumbnailDeviceHelperWnd, ForegroundStaging, IME, MSCTFIME UI]
```

调用前我们上方压着一个 `Chrome_WidgetWin_1`，调用后它不在我们上方了——`SetWindowPos(HWND_TOPMOST)` 真实生效。（其余样本 before==after，是因为事件路径已经把 Z 序修好了，快照拍到的已是修后状态。）

### 1.6 「插到任务栏前驱之下」为什么无效（上一轮证据，本轮据此删掉该方案）

上一轮用 `SetWindowPos(hwnd, GetWindow(Shell_TrayWnd, GW_HWNDPREV), ...)`：**返回 TRUE，但 Z 序完全不变**（trace 的 before/after 完全一致）。原因是任务栏的 owner 链上常年挂着 `ThumbnailDeviceHelperWnd` / `XamlExplorerHostIslandWindow` / `ForegroundStaging` 这类辅助窗口，系统强制它们**永远在 owner（任务栏）之上**，把我们插进它们与任务栏之间会被静默挪回。

### 1.7 本机取证的环境限制（必须说明）

这台构建机的桌面不是真实交互桌面：

- `CopyFromScreen` 只能拿到 372 字节纯黑图 → 无法像素级比对；
- `EnumWindows` / `GetWindow` 链**枚举不到** `Shell_TrayWnd`（`FindWindow` 能拿到、`rect` 正确、`IsWindowVisible=true`）；
- `WindowFromPoint` 恒返回 `Shell_TrayWnd`，即使强制 `HWND_TOPMOST` 后也一样 → 不能作为 Z 序 oracle。

因此本报告的结论建立在**事件时序 + 样式位 + Z 链快照**上；**最终视觉确认（文字是否始终不发灰）必须由用户在真机上看**。`PrintWindow(hwnd, hdc, 2)` 能渲染出监控条内容（`GPU: 45 °C CPU: 27.8 % 下载↓ 21.9`），说明窗口本身有内容、不是空窗。

---

## 2. 「为什么以前要等心跳」

### 2.1 谁把我们压下去

`Shell_TrayWnd` 被激活（点开始按钮 / 点任务栏按钮）时，系统把它当作「刚被激活的置顶窗口」，抬到 TOPMOST band 顶端。我们的窗口在 band 内的相对位置随之被推到任务栏下方。半透明底板一盖，文字就变成「隔一层膜」的灰。

### 2.2 为什么没有即时恢复路径（三条路都被堵死）

1. **前台事件分支主动不动 Z 序**：`WM_FOREGROUND_CHANGED` 的原注释写着「这里不再动 Z 序」，理由是怕把监控条抬到 toast/IME 之上。于是最有信息量的事件被丢弃了。
2. **任务栏钩子收不到开始菜单的事件**：只 hook `Shell_TrayWnd` / `Shell_SecondaryTrayWnd` 子树；Start 的视觉窗是**owned 的 Xaml island**（不是任务栏的子窗口），`is_taskbar_subtree` 过滤直接把它挡掉。
3. **兜底看门狗 5s 一次**：`REPOSITION_WATCHDOG_INTERVAL_MS = 5_000`，而且它只在 rect 变化时走 `need_update` 分支；rect 没变时是否修 Z 序还受 `Z_FIX_MIN_INTERVAL_MS = 500` 限频。

三者叠加 = 「故障窗口期最长 5s，用户看到卡一下」。

### 2.3 修后的闭环（谁触发 / 谁重置顶 / 失败兜底是谁）

```
触发（毫秒级）
 ├─ EVENT_SYSTEM_FOREGROUND（点击开始、点任务栏按钮、Alt-Tab）→ WM_FOREGROUND_CHANGED
 ├─ 任务栏子树 SHOW / HIDE / REORDER / LOCATIONCHANGE → WM_TASKBAR_LOCATION_CHANGED
 │
 ├─→ GeometryManager::ensure_above_taskbar(hwnd)
 │     SetWindowPos(hwnd, HWND_TOPMOST, 0,0,0,0,
 │                  SWP_NOACTIVATE|SWP_NOMOVE|SWP_NOSIZE|SWP_NOSENDCHANGING)
 │     限频：Z_FIX_EVENT_MIN_INTERVAL_MS = 120ms（吸收同一轮动画的事件风暴）
 │
 ├─→ 随后正常的 reposition（rect 变化时）也一律 HWND_TOPMOST + 同上 flags
 │
 └─→ 兜底：5s 看门狗 → 同一分支 → HWND_TOPMOST（限频 Z_FIX_MIN_INTERVAL_MS = 500ms）
```

- **正常路径**延迟从「≤5000ms」降到「≤1 个事件处理」（实测同一毫秒）。
- **失败兜底**仍是 5s 看门狗，但已不是唯一路径。
- 120ms / 500ms 是硬限频，`zfix_total` 在日志里可量化，便于用户复测时核对。

---

## 3. 改动清单（3 文件，+146 / −54）

| 文件 | 改动 |
|---|---|
| [geometry.rs](file:///H:/work/MateX/src-tauri/src/monitor/taskbar/geometry.rs) | 新增 `Z_FIX_EVENT_MIN_INTERVAL_MS=120` 与 `ensure_above_taskbar`；删除 `above_taskbar_insert`；`reposition` 两处 `SetWindowPos` 统一 `HWND_TOPMOST` 并带 `SWP_NOSENDCHANGING`；新增 `z_fix_total` 计数并写进日志 |
| [mod.rs](file:///H:/work/MateX/src-tauri/src/monitor/mod.rs) | `WM_FOREGROUND_CHANGED`、`WM_TASKBAR_LOCATION_CHANGED` 命中即调 `ensure_above_taskbar`；同步修正过时注释 |
| [trace.rs](file:///H:/work/MateX/src-tauri/src/monitor/trace.rs) | 新增 `ex_style()`（`GWL_EXSTYLE` + `0x8` 判定）与 `foreground()`（前台类名+标题）；`self_state` 输出 `self.ex/self.topmost`；`z_snapshot` 附带前台窗口 |

---

## 4. 验证

| 项目 | 结果 |
|---|---|
| 点开始 3 次（开/关） | 3 次都在同一毫秒触发置顶（`zfix_total` 2→3→4→7→8），前台日志确认 `fg=Shell_TrayWnd` |
| Alt-Tab 3 个窗口 | 每次切换各 1 次置顶（`n=8,9,10,11`） |
| 快速切换 20 次 | 4.1s 内 18 次置顶，随切换节奏、无限频穿透 |
| 最小化/恢复 | 由 `ShowWindow` + 事件路径覆盖；本机桌面非真实交互，未见异常日志 |
| 抖动 | 无法像素级验证（环境限制，见 1.7）；日志显示调用频率跟随用户操作，无同毫秒重复 |
| `cargo test --lib layout` | `8 passed; 0 failed` |
| `cargo check --workspace` | 通过（仅 build.rs 的常规提示） |
| `pnpm build` | 通过（`✓ built in 1.97s`） |
| 视觉终验 | **需用户在真机确认** |

---

## 5. owner 方案（初判 b）评估结论：**不采用**

`SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, taskbar_hwnd)` 让监控窗成为任务栏的 owned window。语义上确实优雅：owned 永远紧贴 owner 之上，且不受激活影响。但有两个硬伤：

1. **owner 被销毁会连带销毁 owned 窗口**。Explorer 重启、TranslucentTB 重挂任务栏都会让 `Shell_TrayWnd` 消失——那时监控窗会被系统一并销毁，**永久消失**，比 Z 序问题严重得多，且无法就地恢复（窗口都没了）。
2. 任务栏 owner 链上已经挂着多个 owned 辅助窗（`ThumbnailDeviceHelperWnd`、`XamlExplorerHostIslandWindow`…），这些窗口自身就在 owner 之上，会与我们的相对位置竞争；上一轮实测已证明「插进这条链」会被系统静默挪回。

事件驱动 + `HWND_TOPMOST` 已覆盖同样的场景：TranslucentTB / Explorer 换掉任务栏 HWND 时，`last_taskbar_hwnd` 变化会立刻让几何与 UIA 缓存失效并重新定位（本轮未改动这段，已有逻辑）。

**也没有加 `WM_WINDOWPOSCHANGING` 拦截**：我们的窗口是 `NOACTIVATE` + 分层窗口，外部改它 Z 序的唯一来源就是系统激活逻辑；拦截会与系统打架，收益为零。

---

## 6. TranslucentTB 兼容性

- 用户判断「也可能是 TranslucentTB 在我们窗口上盖了自己的合成层」——**排除**。判据很直接：合成层不会因为我们的 `SetWindowPos` 消失，而实际现象是「心跳一到就恢复」；本轮日志也证实恢复动作就是一次普通的 `SetWindowPos(HWND_TOPMOST)`。
- TranslucentTB 的作用是把任务栏底板做成半透明（Clear / Dynamic）。它**放大了症状的可见度**：被压到下面时不是被实心板盖住，而是被半透明板「蒙一层灰」。
- 本修复不依赖 TranslucentTB 任何行为：只与 `Shell_TrayWnd` 的 HWND 与 Z 序有关。任务栏 HWND 被替换时走已有的失效逻辑。
- 本机不是真实交互桌面，未能对 Clear / Dynamic / Opaque 各模式做像素级比对，**需用户在真机复测**。

---

## 7. 取舍与已知限制

1. **可能盖住 IME 候选框 / toast**：抬到 band 顶端就有这个理论代价。权衡：监控条只占任务栏那条窄带，与 IME 候选框（跟随光标）和 toast（通常在上/右下角）重合概率低；而「被任务栏半透明底板盖住」是必现主诉。原实现为了避免盖 toast 而选择「插到任务栏前驱之下」，恰恰是失效的原因。
2. **事件钩子丢失的极端情况**：`WINEVENT_OUTOFCONTEXT` 钩子在 Explorer 重启后可能失效，此时 5s 看门狗仍是最后一道保险。
3. **本机无法视觉验证**：见 1.7。请用户按「开始开/关 3 次、Alt-Tab 3 次、最小化恢复、快速切 20 次」复测，全程文字不应发灰。

---

## 8. 本次明确「不该改」的项

- **不动 `WM_WINDOWPOSCHANGING`**：理由见第 5 节末。
- **不动 `WS_EX_TOPMOST` 的创建时机 / 窗口样式**：本来就对，问题不在样式。
- **不改 5s 看门狗周期**：它已从「唯一路径」降级为「兜底」，再缩短只会增加无谓的 UIA 探测成本。
- **不引入 owner / 子窗口方案**：理由见第 5 节。
- **不动 `plugins/**` 与 `monitor_plugin_abi/**`**。
