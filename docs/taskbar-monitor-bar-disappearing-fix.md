# 任务栏监控条「消失」问题修复报告

日期：2026-11-05　|　提交：`b8753ba6`　|　分支：`main`（已推送 `origin/main`）

---

## 一、结论先行

### 1. 根因：不是区间定义错，而是**箭头槽容量被算成 0 列**

你的初判说「可用区间可能被定义成 `[Start.right, icons.left]`」。**这一条不成立**——代码里的定义本来就是你要的那种：

```
probe ... icons_zone=[0,132] icons_avail=132 guards=[Start=[132,165]]
```

「图标区左侧」的区间是 `[taskbar_rect.left, min(icons.left, Start.left, Search.left) - gap]`，也就是**从屏幕/工作区左边界到居中组左沿的那片空白区**，宽度 132，正是 `Start.left - margin`。你要求的语义本来就是既有实现。

**真正的根因在排版层**：当可用宽度落在 `[pitch, pitch + 2*gutter)` 这一段时，

| 量 | 值（实测参数） |
|---|---|
| `avail` | 132 |
| `cell_w` / `gap` / `pitch` | 102 / 4 / 106 |
| `gutter`（单侧箭头槽） | 20 |
| 无箭头容量 `C_noarrow = (132+4)/106` | **1** |
| 带箭头容量 `C_arrow = (132-40+4)/106` | **0** |

旧代码只看 `C_arrow`：需要翻页（内容 4 列 > 1 列）时容量归零 → 返回空布局 → `window_width = 0` → 上层隐藏窗口。**这就是用户看到的「整条不见了」。** 修复后的同一帧是：

```
layout key=avail=132 cols=1 pages=4 w=102 ... gutter=20 ... has_content=true
 show  key=x=30 y=1152 w=102 h=48 ... self.visible=true self.rect=(30,1152)-(132,1200) 102x48
```

### 2. 这是上一轮修法的副作用吗？——**是，但它放大了既有缺陷**

上一轮把「塞不下就静默换到托盘侧」删掉了。于是同一个「0 列」结果的表现从「跳到右边托盘侧」变成「直接隐藏」。也就是说：**上一轮没有制造算错，但把「算错」的后果从位置偏变成了完全消失**，所以用户的感知从「跑到右边」升级为「没了」。

### 3. 顺带修掉的第二条「藏起来就再也不出来」路径

- 旧逻辑：探测失败 → 立即隐藏，并 `invalidate_cache()` 清掉 `last_zone` 与 `last_window_width`。
- 任务栏事件（尤其 TranslucentTB 动态切换、Explorer 重挂）会先让缓存失效、紧接着的 UIA 探测可能瞬时不稳。清掉兜底几何后，一旦探测失败就**没有任何恢复路径**，下一次成功探测前一直是隐藏——正是你担心的那类 bug。
- 现在：`invalidate_cache` 只清「下一次必须 SetWindowPos」的 `last_rect`；探测失败但有历史几何时**保持现状继续渲染**，等下一次成功探测校正。
- 还有一处：UIA 路径找不到 Start/Search 时原来用 `TaskbarFrame.left` 兜底（≈屏幕左边），算出的区间是 0 宽 → 隐藏。已改为返回 `None`，交给「探测失败」分支处理。

---

## 二、证据（`MATEINFINITY_TRACE=1`，旧名 `MATE8_TRACE` 的日志原文）

测试机：Win11、1920×1200、任务栏居中、20 个独立探针窗口（`probe01..probe20.exe`）+ 常规应用图标。

### 2.1 故障复现帧（avail=132）

```
[17:48:07.472] trigger=winevent:LOCATIONCHANGE probe key=icons_zone=[0,132]
  mode=Icons source=HWND:MSTaskSwWClass
  taskbar=(0,1152)-(1920,1200) 1920x48  monitor=(0,0)-(1920,1200) 1920x1200
  icons=(165,1152)-(965,1200) 800x48  guards=[Start=[132,165]]
  icons_zone=[0,132] icons_avail=132  tray_zone=[965,1663] tray_avail=698

[17:48:07.472] trigger=winevent:LOCATIONCHANGE layout key=avail=132 cols=1 pages=4 w=102
  mode=Icons avail=132 cell_w=102 gap=4 gutter=20 zone=[0,132]
  page_cols=1 max_page_cols=1 pages=4 overflow=true window_width=102 has_content=true

[17:48:07.485] trigger=winevent:LOCATIONCHANGE show key=x=30 y=1152 w=102 h=48
  reason=reposition x=30 y=1152 w=102 h=48 mode=Icons zone=[0,132] avail=132
  self.visible=true self.rect=(30,1152)-(132,1200) 102x48 self.valid=true
  z.above_taskbar=TaskbarMonitorClass(hwnd=8129330)
```

`gutter=20` 而 `window_width=102`（= 单列 102，不含箭头槽）说明它走的是新加的**无箭头退化分页**分支：能放 1 列就显示，箭头槽省掉，滚轮翻页仍可用。

### 2.2 多图标场景

16 个探针窗口（合计约 20 个任务栏图标）：

```
[17:57:22.918] probe ... icons=(197,1152)-(989,1200) 792x48 guards=[Start=[152,197]]
  icons_zone=[0,152] icons_avail=152
[17:57:22.927] probe ... icons=(241,1152)-(1033,1200) 792x48 guards=[Start=[196,241]]
  icons_zone=[0,196] icons_avail=196
[17:57:22.927] layout key=avail=196 cols=1 pages=4 w=142 ... overflow=true window_width=142
[17:57:22.943] show key=x=54 y=1152 w=142 h=48
  self.visible=true self.rect=(54,1152)-(196,1200) 142x48
```

图标较少时的宽区间（4 列、不溢出、无箭头槽）：

```
[17:56:40.576] show key=x=187 y=1152 w=420 h=48
  mode=Icons zone=[0,607] avail=607 self.visible=true self.rect=(187,1152)-(607,1200) 420x48
```

**物理不可能**的边界（20 个探针全部到齐，居中组几乎占满左侧）：

```
[17:56:59.043] layout key=avail=20 cols=0 pages=0 w=0 ... has_content=false
[17:57:15.564] hide key=reason=capacity-zero
  reason=capacity-zero window_width=0 page_cols=0 pages=0 avail=20 cell_w=102 gap=4
```

`avail=20 < pitch=106`，连一列都放不下，属于「物理不可能」——按你的要求隐藏，并且日志写明了原因。

### 2.3 重启后不是「首帧算错后不再刷新」

```
[17:48:35.074] trigger=startup kind=init detail=pid=8664
[17:48:35.089] trigger=init probe ... icons_zone=[0,164] icons_avail=164
[17:48:35.562] trigger=scheduler:wake show key=x=22 y=1152 w=142 h=48
  self.visible=true client 142x48
```

启动后 0.5s 内首帧即为正确位置与宽度；随后 `winevent:LOCATIONCHANGE` 在 13ms 内跟着图标 reflow 更新（`17:48:07.472` → `17:48:07.485`）。

### 2.4 可见性自校验（区分「主动隐藏」与「被挡住/被合成吞掉」）

对当前监控窗（hwnd=1314042）独立校验：

```
visible=True
rect=(54,1152)-(196,1200) 142x48
cloaked=0            # DwmGetWindowAttribute(DWMWA_CLOAKED)：DWM 未遮蔽
taskbar=1314724
taskbar.prev=TaskbarMonitorClass hwnd=1314042   # 监控窗 = 任务栏的直接前驱
```

### 2.5 Z 序自愈（模拟第三方工具把任务栏重新置顶）

```
immediately taskbar.prev=tooltips_class32
after-8s  taskbar.prev=TaskbarMonitorClass
trace: [17:58:30.567] state key=x=54 w=142 zfix=true ... self.visible=true
```

### 2.6 本次完整运行中没有出现误隐藏

```
hide 原因枚举（本次运行）：reason=capacity-zero、reason=width-zero
```

两者都只在 `avail=20`（放不下一列）时出现，没有任何 `probe-failed` / `taskbar-hidden` 导致的假隐藏。

---

## 三、改动

| 文件 | 改动 |
|---|---|
| `src-tauri/src/monitor/trace.rs`（新增） | `MATEINFINITY_TRACE`（旧名 `MATE8_TRACE` 兼容）门控的文件跟踪日志；按 kind 限流 + 60s 心跳；2MiB 轮换 |
| `taskbar/engine/layout.rs` | 箭头槽容量为 0 但无箭头容量 ≥1 → 退化为无箭头分页（`gutter=0`、仍分页、滚轮可翻）；新增回归单测 |
| `taskbar/geometry.rs` | ① 任务栏不可用原因（`taskbar-hidden` / `taskbar-autohide`）与 `pending_hide_reason`；② HWND 变化时主动失效 UIA/可用区缓存；③ `invalidate_cache` 保留 `last_zone`/`last_window_width`；④ Z 序统一以「任务栏前驱」为插入点；⑤ show/hide 全链路 trace |
| `taskbar/positioning/mod.rs` | `[anchor]` 调试与 trace 合并；trace 记录两个候选区间与各自 avail |
| `taskbar/positioning/win11.rs` | UIA 改用 `TreeScope_Descendants`；找不到 Start/Search 时返回 `None`，不再伪造 0 宽区间 |
| `monitor/mod.rs` | 各消息/事件分支写入触发来源；`plan_and_render` 记录 layout 证据与 hide 原因枚举；探测失败时「有历史几何则保持现状」 |

**隐藏判定（新）**：只有 `taskbar-hidden`、`taskbar-autohide`、全屏、用户托盘关闭、无启用指标、`avail` 连 1 列都放不下才隐藏；每种都带 `reason=` 落日志。

---

## 四、验证

- 单元测试：`cargo test --lib layout` → **8 passed**（含新增 `capacity_one_without_arrow_slot_still_paginates`：avail=120 → cols=1、pages=3、w=96、gutter=0）。
- 编译：`cargo check`、`cargo check --workspace` 均通过（`Finished dev profile`）。
- 实机（Win11 居中）：avail=132 → 窗口 `(30,1152)-(132,1200)`、1 列、4 页；avail=196 → `(54,1152)-(196,1200)`、1 列、4 页；avail=607 → `(187,1152)-(607,1200)`、4 列。
- 重启首帧正确；事件驱动 13ms 跟随；Z 序被抢占后 8s 内自愈。
- 清理：20 个探针进程、`target/tmp-probe`、trace 日志均已删除，工作区干净。

---

## 五、TranslucentTB 兼容性

测试环境：本机已安装并运行 **TranslucentTB 2026.2.0.0**（pid 7688），配置为 Dynamic + desktop/visible window = Clear（其 `settings.json` 受策略保护，未能程序化切成 Acrylic，这是本次验证的限制）。

| 风险点 | 结论 | 证据 |
|---|---|---|
| HWND 被替换 / 缓存陈旧 | 已修 | `paging_metrics` 按 HWND 变化主动失效 `last_zone` + UIA 缓存，并打日志；不再是「只比 rect」 |
| 合成属性被覆盖 / 分层窗被吞 | 未被吞 | 最大化窗口触发 TT 动态切换后 `DwmGetWindowAttribute(CLOAKED)=0`、`IsWindowVisible=true` |
| Z 序退化 | 不会 | `SetWindowPos(Shell_TrayWnd, HWND_TOPMOST)` 后 `taskbar.prev` 变 `tooltips_class32`，8s 内自动恢复为 `TaskbarMonitorClass`（`zfix=true`） |
| 依赖任务栏像素/alpha | 不依赖 | 全程只用 rect + 可见性 + DWM cloak + Z 邻居，不读取任务栏像素或 alpha |

**已知限制**：TT 的 Acrylic / 其它非 Clear 模式未能在本机切换实测（用户配置被系统策略保护）。不过我们的窗口是独立的 `WS_EX_LAYERED` 顶层窗、用 `UpdateLayeredWindow(ULW_ALPHA)` 自绘，不参与任务栏合成属性；TT 改变任务栏 alpha 不会影响我们的像素。若用户遇到 Acrylic 下的特殊合成问题，可临时切 Clear 复现对比，或改用托盘侧锚点。

---

## 六、`MATEINFINITY_TRACE` 排障开关（默认关闭）

- 开启：启动前设置环境变量 `MATEINFINITY_TRACE=1`（release 同样有效；不设置或设为 `0` 完全零 IO）。旧名 `MATE8_TRACE` 仍兼容。
- 输出位置：exe 同目录 `monitor-trace.log`；可用 `MATEINFINITY_TRACE_FILE=<绝对路径>` 覆盖（旧名 `MATE8_TRACE_FILE` 仍兼容）。
- 行格式：
  ```
  [2026-11-05 17:57:22.927] trigger=winevent:LOCATIONCHANGE layout key=avail=196 cols=1 pages=4 w=142 mode=Icons ... self.visible=true ...
  ```
  关键字段：`trigger`（WinEvent / 定时器 / 消息）、`probe`（探测 rect 与两个候选区间及 avail）、`layout`（容量→列数/页数→宽度）、`show`/`hide`（最终结论与原因、`IsWindowVisible`、rect、Z 序邻居）。
- 限流：同一 key 只在状态变化时写，稳定状态每 60s 一行心跳；超过 2MiB 下次启动轮换 `.old`。

---

## 七、限制与「不该改」项

1. **图标极多时仍会隐藏**（`avail < pitch`，实测 20 个新增图标时 avail=20）。这是物理不可能，日志给 `reason=capacity-zero`；替代方案是切「托盘侧锚点」或独立浮窗模式。
2. **未改动**排版算法本身（两阶段贪心 + 分页）、渲染层与插件 ABI：本次问题与它们无关，不做无关重构。
3. **未改** `plugins/**` 与 `monitor_plugin_abi/**`。
4. TT 的 Acrylic 模式未实测（配置受策略保护），只保证不依赖像素与 Z 序自愈。
