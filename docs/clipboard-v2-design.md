# 加强型剪贴板 v2 开发设计文档

> 版本：0.1（草稿）
> 日期：2026-08-20
> 状态：待评审
> 关联模块：`clipboard_plugin`、`monitor_plugin_abi::v3`、宿主导管 `monitor/input.rs`

---

## 1. 背景与现存问题

### 1.1 为什么重做

现有 `clipboard_plugin`（v3 ABI）是一个"剪贴板历史查看器"，它能记录最近 N 条内容并在 `Ctrl+V` 遍历后写回粘贴。但它**没有遵循 Windows 的剪切/复制/粘贴语义**，导致以下 bug：

| # | 问题 | 根因 |
|---|------|------|
| 1 | `Ctrl+V` 粘贴剪切内容后，**源文件/源文本没有删除** | 从没读取 `Preferred DropEffect`（剪切标记），无法区分剪/复 |
| 2 | 剪贴板内容**语义漂移**：`Ctrl+X` 复制完又被 `Ctrl+C` 覆盖，或用其他程序 `Ctrl+C` 后，剪切编辑器把内容当普通副本 | 不感知剪切会话生命周期 |
| 3 | 多媒体支持不足：截图/图片没有 PNG 优先，粘贴回丢透明度、色深 | 只读 24/32bit DIB，丢弃 PNG/增强图元 |
| 4 | Excel/Word/PS 等特定程序复杂格式无法保留结构 | 只读文本，丢弃 BIFF8/HTML/私有格式 |
| 5 | 栈是"大小写都用 VecDeque"的去重列表，**不是 LIFO 且容量不可由用户实质性调节**（虽暴露 `stack_size`，但语义是队列淘汰） | 存储模型与需求不符 |

### 1.2 目标

1. **完全照搬 Windows 现有的剪切/复制/粘贴逻辑**，逐条对齐系统行为，不做"自以为更聪明"的偏离：
   - `Ctrl+C` = 复制（原内容保留）；
   - `Ctrl+X` = 剪切（源内容保留到粘贴后才删除，途中可任意重复粘贴，取消剪切则恢复）；
   - `Ctrl+V` = 粘贴（目标程序按自身格式解析，文件冲突等异常按 Windows 规则处理，见 §7）。
2. **真正的 LIFO 栈存储**，容量可调（用户在设置里改）。
3. **多媒体频全支持**：文本（plain/HTML/RTF）、文件、图片（PNG/DIB/BITMAP/DIBV5）、增强图元、音频等。
4. **保留可无损写回的原始格式链**，让特定程序（Excel/PS/画图）粘贴后结构与源一致。

### 1.3 设计范围

本文档只描述 **Windows 平台的剪贴板语义与加强型剪贴板 v2 的存储/交互设计**。涉及底层 ABI（`ClipboardEvent` 是否要扩展）与宿主管道改动的部分单列小节，避免影响现有 v2/v3 其他插件。

---

## 2. Windows 剪贴板机制总览

### 2.1 一句话模型

> Windows 剪贴板是**一个全局的、Map<格式ID，数据> 的临时存储**，任意窗口可写入（作为 owner）也可读取。写入即覆盖全部旧数据；`WM_CLIPBOARDUPDATE` 在写入完成后广播。

- 一次写入 = 清空旧内容（`EmptyClipboard`）+ 写入多个格式（`SetClipboardData`）。
- 读取方 `EnumClipboardFormats` 枚举可用格式，自行选择要哪种。
- **不存在"剪"与"复"的系统级数据结构差异**：二者写入的格式基本相同，唯一区别是 **`Preferred DropEffect`** 私有格式里的值。

### 2.2 剪切/复制/粘贴的区别（关键）

| 操作 | 写入剪贴板 | 源内容 | 粘贴后处理 |
|------|-----------|--------|-----------|
| `Ctrl+C` 复制 | 数据 + `PreferredDropEffect=COPY(0x01)` | 保留 | 无 |
| `Ctrl+X` 剪切 | 数据 + `PreferredDropEffect=MOVE(0x05，即 COPY\|MOVE)` | 保留（直到粘贴才删） | 目标程序成功接收后，由"剪切发起方+粘贴完成方"协作删除源 |
| `Ctrl+V` 粘贴 | 不写剪贴板 | — | 目标程序按格式读取 |

> 补充：部分应用（如旧版资源管理器）用 `CFSTR_PERFORMEDDROPEFFECT` 记录"实际完成的 drop 效果"。剪切删除源文件的核心依据仍是 **PreferredDropEffect 带 MOVE 位**。

### 2.3 剪贴板监听（现有宿主已具备）

- `AddClipboardFormatListener(hwnd)` + `WM_CLIPBOARDUPDATE` → `dispatch_clipboard_event()` → 插件 `plugin_clipboard_event(ClipboardEvent{format})`。
- 当前 `ClipboardEvent` 只带 **一个** `format`，且宿主给的 format 是通过 `EnumClipboardFormats` 按「文件>图片>文本」优先级取到的**单一**格式。**这不足以重建完整格式链**，是剪贴板语义丢失的关键硬件限制之一（见 §5.1）。

### 2.4 延迟渲染与 owner 存活

- 若源程序是剪贴板 owner 且未实际渲染（delayed rendering），读到的是“延迟承诺”。加强剪贴板必须**主动 `GetClipboardData` 快照**，否则源程序退出后数据丢失。
- 依赖私有格式的粘贴（如 PS 图层）通常**只有在源程序仍运行时可复现**；这是系统/应用层面的固有限制，加强剪贴板做“尽力而为”。

---

## 3. 剪贴板格式全景（支撑“多格式快照”）

### 3.1 标准预定义格式（CF_*）

| CF 值 | 名称 | 说明 | 加强剪贴板是否保存 |
|-------|------|------|---------------|
| 1 | `CF_TEXT` | ANSI 文本 | 否（用 13 代替） |
| 2 | `CF_BITMAP` | HBITMAP 句柄（旧） | 否（少见，转 DIB 或忽略） |
| 3 | `CF_METAFILEPICT` | 图元文件（旧） | 可选 |
| 8 | `CF_DIB` | 位图（BMP 内存） | **是**（兜底） |
| 13 | `CF_UNICODETEXT` | UTF-16 文本 | **是**（主） |
| 14 | `CF_ENHMETAFILE` | 增强图元文件（矢量，Word 图表等） | **是** |
| 15 | `CF_HDROP` | 文件路径列表 | **是**（主） |
| 16 | `CF_LOCALE` | 区域/代码页 | 跟随文本保存 |
| 17 | `CF_DIBV5` | 带 alpha 的位图 | **是**（主） |
| 11/12 | `CF_RIFF`/`CF_WAVE` | 音频 | 可选 |

### 3.2 通用私有/注册格式

| 格式名（注册字符串） | 说明 | 优先级/处理 |
|---------------------|------|------------|
| `Preferred DropEffect` | **剪切/复制标记**，DWORD：1=复制、5=剪切 | **必读**，决定条目是 cut/copy |
| `Performed DropEffect` | 实际完成效果 | 粘贴后读，用于决定是否删除源 |
| `PNG` | PNG 图像（截图、浏览器默认图像格式） | **图片最高优先级**，保留 alpha |
| `JFIF` / `image/jpeg` | JPEG 图像 | 可选 |
| `HTML Format` | 带 CF_HTML 头的富文本/网页 | 文本附随，写回时还原 |
| `Rich Text Format` | RTF（Word 等） | 文本附随 |
| `Rich Text Format Without Objects` | 无 OLE 对象的 RTF | 可选 |
| `UniformResourceLocatorW` | URL 链接（IE/Edge 拖拽） | 文本附随 |
| `text/uri-list` / `text/html` | Chromium 风格 | 可选 |

### 3.3 特定程序/特定格式（重点）

#### Photoshop（PS 图层）

- PS 复制图层的图层数据走**自身私有格式**，并未公开文档化；跨会话、源程序退出后基本无法复用。
- 加强剪贴板策略：**无法可靠无损保存“可编辑图层”**。可行方案是：
  1. 捕获源程序注册的 PS 私有格式原始字节（`EnumClipboardFormats` 里以 `Photoshop` 之类命名的格式），写回时原样还原——**仅当 PS 仍在运行且格式仍可解析时有效**，作为“尽力而为可编辑层”；
  2. 同时保存一份 **PNG/位图快照**作保底——保证即便私有格式不可用，也能“粘贴成平铺图”。
  - 判定：通过枚举格式名包含 `Photoshop` / 是 `CF_DIBV5` 带 alpha 且存在 PS 私有格式来判断。

#### 画图（Paint / mspaint）

- 画图复制选区走标准 **DIB/DIBV5 + 文本**（带透明 / 底色）。加强剪贴板用 DIBV5（32bit, 带 alpha）保存即可，粘贴回画图无损失。

#### Excel 表格

- 复制单元格/区域会同时写入：`CF_UNICODETEXT`（制表/换行分隔的文本）+ `HTML Format`（`<table>` 结构）+ **`BIFF8`/`Biff12`（二进制表格数据，专有）**（可选）+ `CF_DIB` 视觉快照。
- 要让 Word/其他 Office 粘贴仍是**真表格**，必须保留 **BIFF 二进制格式**原始字节；只存文本会退化成“制表符文本”。
- 判定：枚举到名为 `Biff12` / `HTML Format` / `CF_UNICODETEXT` 共存 → 标记为“表格”，优先写回 BIFF，缺失则回退 HTML，再回退纯文本。

#### Word / 富文本

- 复制文字通常写 `CF_UNICODETEXT` + `Rich Text Format` + `CF_ENHMETAFILE`（若有图/对象）。
- 保留 RTF + 增强图元快照，写回时一并还原。

### 3.4 保存策略结论

加强剪贴板对每条内容**保存一份“原始格式链”**，即存入“它读到的全部可序列化格式”，并有下列优先级约定，便于预览与写回：

1. **文本族**（UDT + HTML + RTF + URL + Locale）
2. **文件族**（HDROP 路径；文件本身不入剪贴板，只存路径）
3. **图片族**（PNG > DIBV5 > DIB > 增强图元；其中 PNG/DIB 保留位图，增强图元保留矢量）
4. **表格族**（BIFF8 > HTML(table) > UDT）——本质是文本族的一个带结构子集
5. **私有程序格式**（PS/Execl 等，原始字节 + 保底快照）

---

## 4. 加强型剪贴板 v2 设计

### 4.1 存储模型：LIFO 栈，容量可调

- 用真正的 **栈（LIFO）** + 容量上限 `stack_size`：
  - `push`（新内容）压到**栈顶**（最新）；
  - **栈满时：丢弃栈底，即移除最旧的元素**——这是硬性约束，与 Windows "只保留最新概念"一致，避免无限增长；
  - 容量在设置中调节（推荐 5~100），调小后**立即从栈底开始裁剪**到新容量；调大恢复容量。
- 每个栈条目是 §4.2 的 `ClipEntry` 快照。
- 复用现有 `VecDeque`（`back`=栈顶/最新，`front`=栈底/最旧）：`push_back` 入栈、`pop_front` 淘汰栈底，均为 O(1)。
- 把现有"去重 + 防刷屏"从"静默合并"改为显式、可配置（见 §4.4），且**去重只负责去重，不改变 LIFO 淘汰语义**。

### 4.2 条目数据结构

```rust
pub enum InsertKind {
    Copy,    // Ctrl+C / 程序写入：源保留
    Cut,     // Ctrl+X：源待删
    Program, // 程序主动写入（截图等），非用户剪/复
}

/// 剪贴板数据对象的“全量原始格式快照”（对齐 Ditto：EnumClipboardFormats 逐格式抓 HGLOBAL）
/// 并不为每种组合建强类型变体，而是保存“格式 ID → 原始字节”映射，回放开时整体还原。
pub struct FormatBlock {
    pub c_format: u32,      // CLIPFORMAT 值（含私有格式注册的 ID）
    pub data: Option<Vec<u8>>, // 原始 HGLOBAL 字节；延迟渲染取不到时为 None（交给 fallback 快照）
}

pub struct ClipEntry {
    pub kind: InsertKind,        // 剪/复/程序写入
    pub timestamp: u64,
    pub source_app: String,      // 取前台窗口标题（可选）
    pub formats: Vec<FormatBlock>, // 全量格式链（写回时整体放回）
    pub preview_kind: PreviewKind, // 仅用于显示：Text/File/Image/Table/Private（聚合器判定）
    pub cut_state: CutState,     // 剪切专用，见 §4.5
}

/// 显示用最小聚合标签（不参与存储，只决定预览渲染方式）
pub enum PreviewKind {
    Text,
    Files,
    Image,
    Table,
    Private,
}

pub enum CutState {
    PendingCut,   // 来自 Ctrl+X，尚未粘贴完成
    Committed,    // 已粘贴成功，源可删除
    RolledBack,   // 剪切被取消/超时，源应保留
}
```

> 其中 `preview_kind` 由聚合器（aggregator）按最高优先级判定：表格（BIFF/HTML table > 文本）> 文本（UDT+HTML+RTF）> 文件（CF_HDROP）> 图片（PNG/DIB/DIBV5/EMF）> 私有。写回时把 `formats` 全量放回系统剪贴板，交由目标程序自选，而非只回放单一渲染值——这与 Ditto 保留 `Preferred DropEffect`（MOVE）使其能被识别为移动的做法一致。

### 4.3 捕获 Ctrl+X（剪切）语义

在 `plugin_clipboard_event` 处理里，**不能只看宿主传的单一 format**，应主动 `OpenClipboard` + `EnumClipboardFormats` 完整枚举，检查是否存在格式名等于 `Preferred DropEffect` 的私有格式：

- 读 `Preferred DropEffect` 的 DWORD：
  - 含 `MOVE(0x02)` 位 → `kind = Cut`；
  - 否则 → `kind = Copy`（含纯程序写入，可再按是否有用户 Ctrl 按下细分，见下）。
- **辅助判定（可选增强）**：结合键盘钩子，在写入被触发前记录“用户是否按过 Ctrl+X / Ctrl+C”。剪贴板插件已声明 `INPUT_KEYBOARD`，可监听 `X/C` 键与前一次 `Ctrl` 状态来提高判定准确率（避免把“程序内部调用 Ctrl+C”误判为用户复制）。

### 4.4 去重与防刷屏（可配置，不再静默合并）

当前代码在 `push_entry` 里做“全栈去重 + 时间窗替换栈顶”，导致 LIFO 顺序被打乱。v2 改成：

- `dedup_window_ms`（默认 500）：同一逻辑内容在窗口内只保留一个条目，新的一次**提升到栈顶**（不新增重复）。
- “提升到栈顶”和“新增”都由统一的 `push` 处理；确保栈顶永远是“最新被放入的”。
- **隐私/噪音来源尊重（借鉴 Ditto/CopyQ）**：对贴有隐私或噪音标记的剪贴板内容**不入库**：
  - 尊重系统约定：应用写入且带 `ExcludeClipboardContentFromMonitorProcessing` 标记、或 `CanIncludeInClipboardHistory=0`（密码管理器等）时跳过；
  - 检测常见密码管理器 secret 标记（如 `x-kde-passwordManagerHint`、字母/星号掩码形态）默认丢弃，可配置放行；
  - 可配置按来源应用忽略（如某 App 的高频非必要写入）。

### 4.5 剪切粘贴后的源删除逻辑（核心）

场景：用户在某目录 `Ctrl+X` 文件 → 剪贴板入库 `kind=Cut, cut_state=PendingCut` → 用户切到目标目录 `Ctrl+V` 粘贴。

Windows 中“删除源文件”本应由剪切发起方/粘贴完成方协作，加强剪贴板作为仓库需要承担“发起方”的职责。v2 策略：

1. **任意条目都允许在遍历模式反复粘贴**，不因粘贴一次就删源。
2. 提供 **“粘贴剪切项 = 移动”** 能力：
   - 遍历到 `PendingCut` 条目执行粘贴成功（`SimulatePaste` 之后，通过返回的 `PerformedDropEffect` 或文件已出现来判断，或保守地延迟一次）后，**询问用户**（轻量 toast）是否删除源文件 / 源文本。
   - 若用户确认：文件 → `SHFileOperation`/`MoveFileEx` 或直接删除；文本 → 该条目源无外显副作用，无需动作。
   - 可配置 `auto_delete_cut_src: bool`（默认关，避免误删），开启后自动删除。
3. **取消剪切**：若用户 `Esc` 不粘贴，或剪贴板在入库后又被别的 `Ctrl+C`/新剪切覆盖而条目仍在栈中，将该条目的 `cut_state` 置为 `RolledBack`，**不删除源**（源还留在原处）。
4. 关键安全约定：
   - 只对 `kind=Cut` 且 `cut_state=PendingCut` 的条目做删除；
   - 删除前再次校验“目标已确实收到数据”（尽量依赖 `PerformedDropEffect`，无法取得时用延迟+用户确认兜底）；
   - **文件删除用系统接口走回收站**（`SHFileOperation FOF_ALLOWUNDO`），不直接 `remove_file`。
5. **回写回调依赖 `IDataObject::SetData`（难点，借鉴 Ditto 教训）**：
   - Windows 中判断“粘贴是否完成、是否该删源”，靠目标在粘贴后向**剪贴板数据对象**回写 `CFSTR_PERFORMEDDROPEFFECT` / `CFSTR_PASTESUCCEEDED`（值=MOVE）。这要求**数据对象的所有者**实现 `IDataObject::SetData` 来接收回写。
   - 插件写回剪贴板时**自己就是该数据对象的所有者**，因此必须实现 `IDataObject::SetData` 回调，在收到 `PerformedDropEffect=MOVE`/`PASTESUCCEEDED` 时把对应 `Cut` 条目置 `Committed` 并触发删源。
   - **风险**：Ditto 在此处历史上不稳定（部分场景回退成“复制”不删源、或误删）。v2 采用“SetData 回写为最准信号，但不可靠时以‘延迟 + 用户确认’兜底”，宁可少删不错删（见 §7.7）。

### 4.6 交互流程（沿用现有 Ctrl+V 遍历状态机）

保留现有 `Idle → Standby → Browsing → Idle` 状态机与 `Ctrl+V 下移 / Shift+V 上移 / 松开 Ctrl 粘贴 / Esc 取消`。扩展点：

- 松开 `Ctrl` 粘贴：仅写回选中条目对应的高优先格式（见 §3.4），`SimulatePaste`（现有 `simulate_paste`）。
- 粘贴 `Cut` 条目：额外进入 §4.5 的确认/删除流程。
- 预览文本/图标增加类型细分（区分 表格 / 图片 / 剪切项标记）。

### 4.7 渲染

延续 2×1 grid 预览。剪切条目在预览前加“✂”/特定处理，用户一眼可知是剪切项；图片优先以 PNG 生成缩略图（保留透明度）。

---

## 5. 需要的最小底层改动（宿主/ABI）

> **硬性约定：不改 ABI、不改宿主 `monitor/input.rs`。** 所有增强都必须收敛在 `clipboard_plugin` 插件内部完成。宿主/ABI 相关小节仅作说明，标注为**可选项**，默认不做。

### 5.1 `ClipboardEvent` 扩展（可选项，默认不做）

现有 `ClipboardEvent{ format: u32 }` 只带单一格式，插件无法重建格式链。但插件已持有 `INPUT_CLIPBOARD` + `INPUT_KEYBOARD`，**可在自身 `clipboard_io.rs` 内主动 `OpenClipboard` + `EnumClipboardFormats` 完整枚举**，无需宿主透传更多信号。因此改 ABI 不是必要项。

> 兼容性：追加字段会改结构体布局。因 v3 插件与本宿主同构建、插件为独立 DLL，需**同步升级 ABI 版本**或在事件处理中采用“宿主重新枚举、插件自行枚举”的无需改结构方案（采纳后者，改动最小）。

### 5.2 推荐的最小方案（不改 ABI，采纳）

宿主 `dispatch_clipboard_event` **保持现状**，把“完整格式枚举 + PreferredDropEffect 判定”全部在插件 `clipboard_io` 内完成（插件已可 `OpenClipboard` 自枚举）。即：**不改宿主、不改 ABI 完全在插件实现本 v2**。§5.1 的 ABI 扩展列为**不做**。

### 5.3 键盘钩子辅助（不改宿主）

剪贴板插件已声明 `INPUT_KEYBOARD` 且宿主已为其装钩子（见 [input.rs](file:///h:/work/MateX/src-tauri/src/monitor/input.rs)）。在插件状态机中记录“最近一次用户 Ctrl+X / Ctrl+C / 其它程序写入”的判定信息，带进剪贴板入库流程，辅助区分用户剪切与程序写入。同样在插件内部完成。

---

## 6. 实施清单

- [ ] **`clipboard_io.rs`**：扩充分格式枚举与读取
  - [ ] 支持 `Preferred DropEffect` 读取（判定 Cut/Copy）
  - [ ] 图片：PNG / DIBV5（32bit 带 alpha）/ EMF 读取
  - [ ] 表格：BIFF8 / Biff12 / HTML(table) 读取与保留
  - [ ] 私有格式（PS 等）原始字节捕获与回退快照
- [ ] **`lib.rs`**
  - [ ] `ClipEntry` 数据结构按 §4.2 重构
  - [ ] `push_entry`：真 LIFO + 可配置去重窗口 + 容量裁剪（满则弃栈底）
  - [ ] `CutState` 生命周期管理（PendingCut→Committed/RolledBack）
  - [ ] 粘贴逻辑：写回高优先格式链 + 剪切项删除（走回收站，可配置自动删除）
  - [ ] 渲染：类型细分预览 + 剪切标记
  - [ ] 文件冲突等 Windows 异常处理（见 §7）
- [ ] **配置项**：`stack_size`（5~100）、`dedup_window_ms`、`auto_delete_cut_src`
- [ ] **宿主/ABI**：可选，见 §5
- [ ] 编译测试（`cargo build` in `clipboard_plugin`）后再交付

---

## 7. Windows 异常与交互处理

> 核心原则：**文件层面的复制/剪切/删除必须完全照搬 Windows 资源管理器的行为与交互**，而不是粗暴调用 `fs::copy` / `fs::remove_file`。本插件只负责"把内容写回系统剪贴板 + 触发粘贴"；真正落盘的文件/文本搬运由目标程序完成。但**当插件需要主动移动/删除剪切源文件、或在粘贴后处理同名冲突时**，需对齐下述规则。

### 7.1 文件复制/移动/删除：用系统能力，不用 `std::fs`

| 操作 | Windows 行为 | 插件做法 |
|------|-------------|---------|
| 移动（剪切→粘贴，同分区） | 元数据改名/移动，瞬时完成 | 插件不直接搬，交给目标程序 paste；若需插件代搬则用 `IFileOperation`（COM） |
| 移动（剪切→粘贴，跨分区） | 复制+删除源，耗时，可能有进度 | 用 `IFileOperation`，会显示系统进度/冲突对话框 |
| 复制（Ctrl+C→粘贴） | 生成副本 | 目标程序 paste 处理；插件不负责 |
| 删除源文件（剪切提交后） | 放入回收站，可撤销 | `SHFileOperation(FOF_ALLOWUNDO)` 走回收站，**禁止 `std::fs::remove`** |

> 统一的底层载体：Win32 `IFileOperation`（新）/ `SHFileOperationW`（旧）封装了进度、冲突、确认、权限、回收站等全部交互，是"照搬 Windows 行为"的正路。`SHFILEOPSTRUCT` 已有 windows crate 绑定，落地成本低。

### 7.2 目标同名冲突 —— 弹窗处理

场景：粘贴的文件在目标目录已存在同名文件。

- **Windows 行为**：弹出冲突对话框，给用户三个选择：**替换 / 跳过 / 保留两者（限多文件）**，并提供"对每个项目都这样"的勾选；涉及只读目标还会多一道确认。
- **插件策略（默认优先）**：走 `IFileOperation` / `SHFileOperation`（**不置 `FOF_NOCONFIRMATION`**），让系统自带冲突对话框处理，**不自己重复弹窗**。
- **兜底（系统对话框不可用/场景受限时）**：插件自建一个轻量确认弹窗，选项对齐 Windows 三选一（替换/跳过/保留两者），把用户选择映射到 `IFileOperation` 的 `FOF_RENAMEONCOLLISION`（保留两者）、`FOF_NOCONFIRMATION`（替换）等标志。

### 7.3 目标同名且为只读 / 隐藏 / 系统属性

- 只读目标：Windows 先弹"确认用只读文件替换"；插件同走 `IFileOperation`（不抑制确认，交给系统）。
- 隐藏/系统文件：Windows 会额外确认；插件同样不抑制，交给系统。
- 仅当插件判断当前在隐藏冲突确认时，`FOF_NOCONFIRMATION` 组合需谨慎，避免静默覆盖只读文件。

### 7.4 同一目录复制 —— 自动生成" - 副本"

场景：在文件所在目录内直接复制（Ctrl+C + Ctrl+V 到同一文件夹）。

- Windows 行为：自动生成 `文件名 - 副本`、`文件名 - 副本 (2)`、`文件名 - 副本 (3)`…… 的递增名称，**不弹冲突窗**。
- 插件策略：文件名冲突且目标 = 源目录时，启用递增后缀重命名（等价 `FOF_RENAMEONCOLLISION`）。若插件通过系统 paste 触发，目标程序（资源管理器）已自带该逻辑，插件无需干预；**仅当插件代搬文件时**需自行实现递增命名。

### 7.5 剪切跨分区（跨卷）移动

- 同分区剪切 = 移动（快）；跨分区剪切 = 复制+删除源（慢，可能弹进度）。
- 插件在"删除剪切源"决策前，需区分：若源已经因目标程序跨卷复制而仍存在，且用户确认，才删除；若本就在同卷被移动（源已不存在），无需删除。**删除前必须再校验源文件是否存在**。

### 7.6 其它异常

| 场景 | Windows 行为 | 插件处理 |
|------|-------------|---------|
| 目标路径过长（>260，未启用长路径） | 报错拒绝 | 检查路径长度，报错并提示，不静默失败 |
| 目标磁盘/设备已满 | 弹错误，复制中止 | 捕获 `IFileOperation` 错误，反馈到预览/日志 |
| 源文件被占用/被移动（剪切删除时） | 失败提示 | 删除失败走回收站仍失败则提示"跳过"，源保留，条目置 RolledBack |
| 目标为只读目录/无写权限 | 权限弹窗/拒绝 | 交给系统处理，捕获错误提示 |
| 非法目标 / 无效路径 / 文件名含非法字符 | 拒绝复制 | 与 Windows 相同，校验后拒绝 |
| 用户按 Esc 取消大文件复制/移动 | 中止操作 | 支持中止（`IFileOperation` 可取消），丢弃半成品 |
| 磁盘写一半崩溃 | — | 不落盘则由目标程序负责；插件不产生中间文件 |

### 7.7 安全底线（强化）

1. **删除源永远走回收站、永远可撤销**，且只在 `kind=Cut && cut_state=PendingCut` 时触发。
2. **粘贴完成确认**：未能确认"目标确已收到数据"时，不删除源；无法取得 `PerformedDropEffect` 时用"粘贴后延迟 + 用户确认"兜底。
3. 同名冲突**默认交给系统对话框**，插件自建弹窗仅是兜底。
4. 多文件剪切重复粘贴：只删一次源，其余为复制，不重复删、不误删。

---

## 8. 边界与安全

| 场景 | 处理 |
|------|------|
| 剪切后源文件被占用/已被移动 | 删除失败不报错，提示后跳过（走回收站不静默失败） |
| 剪切项被连续粘贴多次 | 只删一次源；多次粘贴仅复制，不重复删 |
| 用户来源程序私写剪贴板（截图等） | 判为 `Program`，不走删除逻辑 |
| 私有格式（PS 图层）源退出 | 回退到 PNG 快照粘贴（平铺图），提示“图层已平铺” |
| 图片非常大 | PNG 若过大改用 DIB，缩略图单独缩放，避免内存峰值 |
| 取消剪切 / 剪贴板被覆盖 | 条目置 `RolledBack`，源保留 |
| 隐私（密码管理器写剪贴板） | 可配置“忽略可看出密文的瞬时内容”或提供清除全部 |

---

## 9. 验收标准

1. 在某文件夹 `Ctrl+X`，加强剪贴板收到 `Cut` 条目；在新位置通过本插件粘贴，确认收到后再删源文件（默认需确认，或按配置自动删），原文件进入回收站。
2. `Ctrl+C` 的文件/文本粘贴后源保留，绝不删除。
3. 截图（Win+Shift+S）入库为 PNG（保留 alpha），粘贴回画图无白底。
4. 从 Excel 复制单元格，粘贴进 Word 为**真表格**（BIFF 优先）。
5. 从 PS 复制图层，在 PS 仍在运行时可编辑图层粘贴；PS 退出后粘贴为平铺图且不崩溃。
6. 栈是严格 LIFO：新复制排最前，容量调节后立即裁剪，超容量淘汰最旧。
7. 目标同名冲突：优先弹系统冲突框（替换/跳过/保留两者）；系统框不可用时插件自建三选一弹窗兜底，行为与 Windows 一致。
8. 同目录复制：目标程序生成 ` - 副本` 递增命名；插件代搬文件时自行实现同样命名，不弹冲突窗。
9. 剪切跨分区：删除源前校验源仍存在且用户确认；同分区被移动（源已不存在）则不再删除。
10. 只读/隐藏/系统目标、路径过长、磁盘满等异常均不静默失败，有明确提示；删除源永远走回收站可撤销。
11. 密码管理器/私写剪贴板默认不入库（尊重 `CanIncludeInClipboardHistory=0` 等），不会把明文密码留在历史里。

---

## 10. 开源实现对比与借鉴

### 10.1 三款主流实现横向对比

| 维度 | Ditto | CopyQ | Win10/11 Win+V |
|------|-------|-------|----------------|
| 语言/框架 | C/C++ + Win32 API + GDI | C++17 + Qt 5/6 | 闭源系统组件 |
| 监控 | 剪贴板查看器链 `WM_DRAWCLIPBOARD` | 独立 monitor 进程（Qt `QClipboard`） | 系统 CLIP 服务 |
| 格式快照 | `EnumClipboardFormats` **全量枚举 + 逐格式 HGLOBAL 原样存取** | 经 Qt `QMimeData` 抽象，Win32 私有格式易被改名/丢失 | 仅 text / HTML / bitmap，**不支持文件** |
| 私有格式保留 | **强**（Excel BIFF、PS 私有等以 BLOB 原样存取回放） | 弱（要求手动把 MIME 加入 data 列表） | 无 |
| 剪切语义 | 读取 `PreferredDropEffect` 并回放；删源走 `IDataObject::SetData` 回写（**历史上不稳定**） | 基本不识别，退化为复制（Issue #3391） | 不支持文件 |
| 持久化 | SQLite（`main` + `Data` BLOB，多 clip 复用数据行去重） | 按页签二进制 `.dat` + 大数据外置目录 | 内存 25 条 / 云 |
| 容量 | 默认按时间清理 | 每页签可配（默认 200，最高 10 万） | 固定 25 |
| 隐私尊重 | 可忽略 `ExcludeClipboardContentFromMonitorProcessing`、`CanIncludeInClipboardHistory` | 密码管理器 secret 格式默认丢弃 | 尊重 `CanIncludeInClipboardHistory=0` |

### 10.2 本次据此对文档的补充

| 借鉴点 | 来源 | 落点 |
|--------|------|------|
| 全量 `EnumClipboardFormats` 快照 + 聚合器选最高优先级预览 | Ditto | 强化 **§3.4 / §4.2** 的“原始格式链”表述，简化为格式 map |
| 隐私/噪音格式尊重（`CanIncludeInClipboardHistory`、密码管理器 secret） | Ditto/CopyQ | 新增 **§4.4** 隐私条目 |
| 剪切删源依赖 `IDataObject::SetData` 回写，且不可靠时以延迟+用户确认兜底 | Ditto（meet 责任）+ 微软 `datascenarios` | 新增 **§4.5-5** |

### 10.3 明确不采纳的做法

- **不照搬 CopyQ 的 Qt 抽象层**：它虽跨平台，但会破坏 Win32 私有格式、丢失剪切语义——与本项目“最大保真 + 文件剪切”目标冲突。
- **不照搬 Win+V 的三格式+4MB+25 条限制**：我们明确要支持文件、私有格式、更大容量。
- **不引入 SQLite 跨会话持久化**：Ditto 的数据库方案（§10.1）能力强但太重，与本插件的轻量定位不符；历史**仅存内存**，进程结束即清空。
- **剪贴板监控**：本宿主已用 `AddClipboardFormatListener + WM_CLIPBOARDUPDATE`，优于 Ditto 的查看器链（更现代、不抢占链上唯一位置），保持现状。