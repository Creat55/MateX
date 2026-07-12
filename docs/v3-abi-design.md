# MateX Plugin ABI v3 需求文档

> 版本：v2.0（最终稿）  
> 日期：2026-07-09  
> 状态：定稿

---

## 1. 概述

### 1.1 目标

在 v1（label+value+unit 三段式）、v2（cells_text 整文本模式）基础上，引入 **v3 插件 ABI**，让插件获得 **区域自绘权** 和 **全局输入事件接入权**。

v3 不再由宿主替插件画文字，而是把 taskbar 的一个子区域（最多 2 行 × 3 列）交给插件，插件通过宿主提供的渲染函数表自绘任意内容（示波器、进度条、动态图形等）。同时宿主提供全局键盘钩子、剪贴板变更通知，让 v3 插件能响应系统级交互。

### 1.2 v1 / v2 / v3 对比

| 维度 | v1 | v2 | v3 |
|------|----|----|----|
| 数据模型 | 多 metric，每个 label+value+unit | 单整体，cells_text 数组 | 单整体，自绘 |
| 网格申请 | 隐式 1×1 | m×n（m,n∈{1,2}） | m×n（m∈{1,2}, n∈{1,2,3}） |
| 渲染方 | 宿主 D2D 画文字 | 宿主 D2D 画文字 | **插件通过宿主渲染函数表自绘** |
| 配置项 | 无 | 有（config_items） | 有（复用 v2 config_items） |
| 输入事件 | 无 | 无 | **键盘钩子 + 剪贴板通知** |
| 典型插件 | CPU/GPU 监控 | 天气滚动 | 剪贴板管理器、音乐播放器 |

### 1.3 设计原则

1. **ABI 稳定优先**：渲染能力通过 C ABI 函数表暴露，不传递 COM 指针，不绑定 windows crate 版本。
2. **渲染隔离**：v3 插件在宿主的 BeginDraw/EndDraw 之间绘制，宿主用 PushAxisAlignedClip 保证插件不越界。
3. **宿主托管资源**：所有 D2D 资源（brush/text_format/bitmap）由宿主创建和管理，插件只持有不透明句柄。
4. **错误隔离**：插件 render panic 不影响 taskbar，宿主用 catch_unwind 兜底。
5. **输入事件可选**：插件声明需要哪些输入事件，宿主按需安装钩子。

---

## 2. 应用场景

### 2.1 加强型剪贴板

#### 2.1.1 核心价值

Windows 原生剪贴板只保留最近一条，复制新内容即覆盖旧的。本插件提供一个**历史栈**，记录最近 N 条剪贴板内容，用户通过 Ctrl+V 遍历模式在历史中挑选，实现"复制多条、选择粘贴"。

#### 2.1.2 交互流程

**遍历模式状态机**：

```
                   [空闲]
                     │
            Ctrl 按下（VK_CONTROL down）
                     ▼
                  [待命]
                     │
              V 按下（VK_V down）
                     ▼
              [遍历模式]  ◄──── 保持 Ctrl，再按 V（向下遍历）
                     │       ◄──── 保持 Ctrl，按 Shift+V（向上遍历）
                     │
       ┌─────────────┼─────────────┐
       │             │             │
   Ctrl 释放      Esc 按下      栈空
       │             │             │
       ▼             ▼             ▼
   [粘贴选中项]  [取消，不粘贴]  [提示空栈，回空闲]
   (SendInput       回空闲
    模拟 Ctrl+V)
```

**详细动作表**：

| 当前状态 | 动作 | 效果 | 下一个状态 |
|---------|------|------|-----------|
| 空闲 | Ctrl 按下 | 记录待命时间 | 待命 |
| 待命 | V 按下 | 钩子拦截，显示栈顶内容预览 | 遍历模式 |
| 待命 | Ctrl 释放 | 无操作 | 空闲 |
| 遍历模式 | V 按下 | 钩子拦截，栈指针下移，刷新预览 | 遍历模式 |
| 遍历模式 | Shift+V 按下 | 钩子拦截，栈指针上移，刷新预览 | 遍历模式 |
| 遍历模式 | Ctrl 释放 | 写回选中项到系统剪贴板，SendInput 模拟 Ctrl+V | 空闲 |
| 遍历模式 | Esc 按下 | 钩子拦截，取消，不粘贴 | 空闲 |
| 遍历模式 | 栈空（栈指针越界） | 提示"无更早内容" | 遍历模式（保持原位） |

**关键技术点**：
- 遍历模式下 V 键必须被钩子拦截（return 1），否则系统会触发默认粘贴
- Ctrl 释放时不能直接粘贴（此时 Ctrl 已松开，系统粘贴机制失效），需要：写回剪贴板 → 短延迟（50ms）→ SendInput 模拟 Ctrl+V
- Esc 拦截后不传递，防止其他应用响应

#### 2.1.3 内容类型与存储

监听 `WM_CLIPBOARDUPDATE`，捕获所有剪贴板变化（不限于 Ctrl+C，包括截图工具、密码管理器、程序写入等）。按内容格式分类存储：

| 剪贴板格式 | 存储内容 | 预览渲染方式 |
|-----------|---------|------------|
| `CF_UNICODETEXT` | String 原文 | 前 N 行文本 + 省略号（`preview_lines` 控制） |
| `CF_HDROP`（文件） | 路径列表 `Vec<String>` | 单个文件：📄 + 文件名；多个文件：📦 + "N 个文件" |
| `CF_BITMAP` / `CF_DIB` | 缩略图位图句柄（宿主 create_bitmap 创建，缩放至 32×32 适配 tile 高度） | 缩略图 + "W×H" 尺寸标注 |

**ClipEntry 数据结构**（插件内部）：

```rust
enum ClipContent {
    Text(String),
    Files(Vec<String>),       // 路径列表
    Image(*const c_void),     // 宿主位图句柄
}

struct ClipEntry {
    content: ClipContent,
    timestamp: u64,           // 复制时间（用于排序/显示）
    source: String,           // 来源应用（可选，通过 GetForegroundWindow 获取窗口标题）
}
```

**入栈策略**：
- 去重：与栈顶内容完全相同则不入栈（避免某些应用重复写入）
- 防刷屏：500ms 内连续写入只保留最后一次（某些应用会分多次写入同一格式）
- 容量限制：超过 `stack_size` 时丢弃栈底
- 栈指针：遍历时从栈顶（最新）开始，V 键向下（更早），Shift+V 向上（更新）

#### 2.1.4 渲染方案

申请 `CELL_2X1` 网格（2 行 1 列，每行 96×18px 物理像素左右）：

**遍历模式渲染**：

```
┌──────────────────────────┐
│ 📄 quarterly_report.docx  │  ← top: 内容预览（图标 + 文本）
├──────────────────────────┤
│ 3/10           ← 文字 →   │  ← bottom: 栈位置 + 内容类型
└──────────────────────────┘
```

- top 行：根据内容类型画图标 + 预览文本
  - 文字：`📝` + 前 N 行（preview_lines 控制，默认 2 行，超出显示 "…"）
  - 文件：`📄` + 文件名（单个）/ `📦` + "N 个文件"（多个）
  - 图像：缩略图（左侧 32×32）+ 右侧尺寸标注 "1920×1080"
- bottom 行：左侧栈位置 "3/10"（当前/总数），右侧内容类型标签 "文字/文件/图像"

**空闲模式渲染**：

```
┌──────────────────────────┐
│ 📋 剪贴板                │  ← top: 标题
├──────────────────────────┤
│ 10 条记录        ← 文字 →  │  ← bottom: 记录数 + 最新内容类型
└──────────────────────────┘
```

- 空闲时显示当前栈状态，让用户知道有历史记录可用
- 如栈为空则显示 "📋 暂无记录"

#### 2.1.5 配置项

| key | kind | default | 说明 |
|-----|------|---------|------|
| `stack_size` | number | 10 | 栈最大容量（建议 5-50） |
| `preview_lines` | number | 2 | 文本预览行数（1-4） |

#### 2.1.6 边界情况

- **图像过大**：create_bitmap 时缩放至 32×32，避免内存占用过高
- **文件路径超长**：预览时截断，显示前 N 字符 + "..."
- **栈为空时遍历**：V 按下提示 "暂无记录"，不进入遍历模式
- **遍历中又有新复制**：退出遍历模式，新内容入栈，回空闲状态
- **插件禁用（mask=0）**：不安装钩子，不监听剪贴板，栈内容保留但不更新

---

### 2.2 简易音乐播放器

#### 2.2.1 核心价值

在 taskbar 上显示当前播放的音乐信息（歌名、进度），支持全局快捷键控制播放，可选实时音频示波器（波形/频谱）。纯键盘控制，不占用 taskbar 鼠标交互。

#### 2.2.2 播放流程

```
[启动] → 加载 music_dir 下的音频文件 → [文件列表为空]
                                      │
                                      ▼
                                 [显示"无音乐"]
                                      │
                              用户配置 music_dir
                                      ▼
                                  [加载文件列表]
                                      │
                          用户按播放快捷键（Ctrl+Shift+P）
                                      ▼
                                   [播放中] ◄──── 音频流回调驱动重绘
                                      │
                    ┌─────────────────┼─────────────────┐
                    │                 │                 │
            下一首快捷键         上一首快捷键        播放/暂停快捷键
                    │                 │                 │
                    ▼                 ▼                 ▼
               [下一首]          [上一首]           [暂停/恢复]
            index++           index--           停止/恢复 PCM 流
```

#### 2.2.3 音频实现

**库选择**：`cpal`（跨平台音频 I/O，底层 WASAPI 绑定）+ `rustfft`（纯 Rust FFT）+ `symphonia`（音频解码，支持 MP3/WAV/FLAC/OGG）。

**播放架构**：

```rust
struct PlayerState {
    playlist: Vec<PathBuf>,      // music_dir 下的音频文件列表
    current_index: usize,        // 当前播放索引
    is_playing: bool,            // 播放/暂停
    position_sec: f64,           // 当前播放位置（秒）
    duration_sec: f64,           // 当前曲目总时长（秒）
    volume: f32,                 // 音量 0.0-1.0
    pcm_buffer: Vec<f32>,        // 最近 N 个采样（用于示波器）
    sample_rate: u32,            // 采样率
}
```

**数据流**：
1. cpal 打开输出流，配置 sample_rate + channels
2. cpal 回调（data callback）：
   - 从 symphonia 解码器读取 PCM 数据填入 cpal 输出缓冲
   - 同时把最近 1024 个采样存入 `pcm_buffer`（供示波器用）
   - 更新 `position_sec`
3. 曲目播放完毕：自动 index++ 播放下一首，列表末尾则循环到第一首

**示波器数据**：
- 波形模式：直接用 `pcm_buffer` 的 1024 个采样画折线
- 频谱模式：对 `pcm_buffer` 做 FFT（rustfft），取前 64 个频段画柱状图
- 暂停时：pcm_buffer 冻结，示波器显示静态波形

#### 2.2.4 交互

**全部通过全局快捷键**，无需鼠标交互：

| 动作 | 效果 | 默认快捷键 |
|------|------|-----------|
| 播放/暂停 | 切换播放状态 | Ctrl+Shift+P |
| 下一首 | index++，播放下一首 | Ctrl+Shift+N |
| 上一首 | index--，播放上一首 | Ctrl+Shift+B |
| 音量+ | volume += 0.1（上限 1.0） | Ctrl+Shift+Up |
| 音量- | volume -= 0.1（下限 0.0） | Ctrl+Shift+Down |

快捷键通过 WH_KEYBOARD_LL 钩子捕获，钩子回调解析用户配置的快捷键字符串（如 "Ctrl+Shift+P"）匹配 VK 组合。

**快捷键解析**：配置值为字符串，插件解析格式 `Mod1+Mod2+...+Key`：
- Mod: Ctrl/Shift/Alt/Win
- Key: 字母键（A-Z）、方向键（Up/Down/Left/Right）、F1-F12 等
- 示例：`Ctrl+Shift+P` → (MOD_CTRL|MOD_SHIFT, 'P')

#### 2.2.5 渲染方案

申请 `CELL_2X2` 网格（2 行 2 列，192×36px 物理像素左右，空间充足）：

**播放中渲染**：

```
┌────────────────────────────┬────────────────────────────┐
│ 🎵 晴天 - 周杰伦    ▶       │                            │
├────────────────────────────┤   示波器区域（2×1 跨列）     │
│ 01:23 ▓▓▓▓▓░░░░░░░ 04:35   │                            │
└────────────────────────────┴────────────────────────────┘
```

实际布局（2×2 网格，4 个 cell）：
- **左上 cell**：歌名 + 播放状态图标（▶ 播放中 / ⏸ 暂停）
- **左下 cell**：进度条
  - 左侧当前时间 "01:23"
  - 中间进度条（fill_rect 画底色 + fill_rect 画已播放部分）
  - 右侧总时长 "04:35"
- **右侧 2 个 cell 合并**（跨 2 行）：示波器区域
  - wave 模式：draw_line 画波形折线
  - spectrum 模式：fill_rect 画 64 个频段柱状图
  - off 模式：不画，右侧留空或显示专辑封面（如有）

**暂停时渲染**：播放状态图标变为 ⏸，示波器冻结。

**无音乐时渲染**：

```
┌────────────────────────────┬────────────────────────────┐
│ 🎵 无音乐                  │                            │
├────────────────────────────┤       （空）                │
│ 请在设置中配置音乐目录      │                            │
└────────────────────────────┴────────────────────────────┘
```

#### 2.2.6 配置项

| key | kind | default | 说明 |
|-----|------|---------|------|
| `music_dir` | text | "" | 播放目录（扫描此目录下所有支持的音频文件） |
| `play_pause_key` | text | "Ctrl+Shift+P" | 播放/暂停快捷键 |
| `next_key` | text | "Ctrl+Shift+N" | 下一首快捷键 |
| `prev_key` | text | "Ctrl+Shift+B" | 上一首快捷键 |
| `volume_up_key` | text | "Ctrl+Shift+Up" | 音量+快捷键 |
| `volume_down_key` | text | "Ctrl+Shift+Down" | 音量-快捷键 |
| `show_oscilloscope` | select | "wave" | 示波器模式：off / wave / spectrum |

#### 2.2.7 重绘驱动

音乐播放器需要持续刷新（进度条每秒前进、示波器 30fps）：

- **播放中**：插件内部起 30fps 定时器线程，每次 tick 调 `HostApi.request_redraw`，宿主收到后调 `plugin_fetch`（返回 true）+ `plugin_render`
- **暂停时**：停止定时器，只在状态变化时请求重绘
- **CPU 优化**：暂停时零开销（不请求重绘）；播放时 30fps 重绘约消耗 1-2% CPU（示波器渲染占主要部分）

#### 2.2.8 边界情况

- **music_dir 为空或不存在**：显示 "无音乐"，快捷键无响应
- **music_dir 下无音频文件**：同上
- **音频文件损坏**：跳过该文件，自动播放下一首
- **播放列表只有一首**：下一首/上一首循环到自身
- **音量调节超界**：clamp 到 [0.0, 1.0]
- **插件禁用（mask=0）**：停止播放，停止定时器，不响应快捷键，栈内容保留但不更新

---

## 3. ABI 设计

### 3.1 版本常量

```rust
pub const ABI_VERSION_V3: u32 = 3;
```

### 3.2 GridRequest 扩展

```rust
impl GridRequest {
    pub const fn is_valid(self) -> bool {
        (self.rows == 1 || self.rows == 2) && (self.cols >= 1 && self.cols <= 3)
    }
    pub const CELL_1X3: Self = GridRequest::new(1, 3);
    pub const CELL_2X3: Self = GridRequest::new(2, 3);
}
```

v2 插件 cols 仍限 {1,2}，v3 才允许 3。校验在 host 侧 load_v3 里做。

### 3.3 渲染函数表（核心设计）

**不直接传 COM 指针**，而是宿主提供一组 C ABI 渲染函数。插件通过函数表调用，不依赖 windows crate。

```rust
// monitor_plugin_abi/src/v3.rs

/// 颜色：0xAARRGGBB（alpha 在高位）
pub type Color = u32;

/// 文本对齐：0=左, 1=右, 2=居中
pub const TEXT_ALIGN_LEFT: u32 = 0;
pub const TEXT_ALIGN_RIGHT: u32 = 1;
pub const TEXT_ALIGN_CENTER: u32 = 2;

/// 不透明渲染目标句柄（宿主内部 D2D target 包装，插件只透传）
#[repr(C)]
pub struct HostTarget {
    _opaque: [u8; 0],
}

/// 宿主提供的渲染函数表。
///
/// 字段顺序固定，新函数只能追加到末尾（向前兼容）。
/// 插件在 init 时拿到此表，保存供 plugin_render 使用。
#[repr(C)]
pub struct HostRenderApi {
    /// 画文本（自动启用颜色字体，支持 emoji）
    /// font_size 单位为物理像素
    pub draw_text: Option<extern "C" fn(
        target: *const HostTarget,
        rect: *const f32,        // [left, top, right, bottom]
        text: *const c_char,
        font_size: f32,
        color: Color,
        align: u32,              // TEXT_ALIGN_*
    )>,

    /// 填充矩形
    pub fill_rect: Option<extern "C" fn(
        target: *const HostTarget,
        rect: *const f32,
        color: Color,
    )>,

    /// 画矩形边框
    pub draw_rect: Option<extern "C" fn(
        target: *const HostTarget,
        rect: *const f32,
        color: Color,
        stroke_width: f32,
    )>,

    /// 画线
    pub draw_line: Option<extern "C" fn(
        target: *const HostTarget,
        x1: f32, y1: f32, x2: f32, y2: f32,
        color: Color,
        stroke_width: f32,
    )>,

    /// 画圆
    pub draw_circle: Option<extern "C" fn(
        target: *const HostTarget,
        cx: f32, cy: f32, radius: f32,
        color: Color,
        stroke_width: f32,
    )>,

    /// 画位图（剪贴板图像缩略图用）
    /// bitmap 句柄来自 HostApi::create_bitmap
    pub draw_bitmap: Option<extern "C" fn(
        target: *const HostTarget,
        bitmap: *const c_void,
        dst_rect: *const f32,    // 目标区域
        src_rect: *const f32,    // 源区域（可传 null 表示整图）
    )>,
}
unsafe impl Sync for HostRenderApi {}
```

### 3.4 HostApi 扩展

```rust
#[repr(C)]
pub struct HostApi {
    // === 原有字段（v1/v2） ===
    pub alert: Option<AlertCallback>,
    pub log: Option<LogCallback>,
    pub get_config: Option<GetConfigCallback>,
    pub get_timestamp: Option<GetTimestampCallback>,

    // === v3 新增 ===
    /// 渲染函数表（静态，插件保存供 plugin_render 使用）
    pub render_api: *const HostRenderApi,

    /// 创建位图（从 BGRA 像素数据）
    /// 返回不透明句柄，插件用完调 destroy_bitmap 释放
    pub create_bitmap: Option<extern "C" fn(
        data: *const u8,    // BGRA 像素数据
        width: u32,
        height: u32,
    ) -> *const c_void>,

    /// 销毁位图
    pub destroy_bitmap: Option<extern "C" fn(bitmap: *const c_void)>,

    /// 请求重绘（插件主动驱动动画）
    pub request_redraw: Option<extern "C" fn(plugin_id: *const c_char)>,
}
```

### 3.5 输入事件结构

```rust
/// 键盘事件
#[repr(C)]
pub struct KeyEvent {
    pub vk: u32,           // Windows 虚拟键码
    pub down: bool,        // true=按下, false=释放
    pub modifiers: u32,    // MOD_* 位组合
    pub repeat: bool,      // 自动重复
}

pub const MOD_CTRL: u32 = 1 << 0;
pub const MOD_SHIFT: u32 = 1 << 1;
pub const MOD_ALT: u32 = 1 << 2;
pub const MOD_WIN: u32 = 1 << 3;

/// 剪贴板变更事件
#[repr(C)]
pub struct ClipboardEvent {
    pub format: u32,  // CF_TEXT / CF_HDROP / CF_BITMAP 等
}
```

### 3.6 PluginInfoV3

```rust
#[repr(C)]
pub struct PluginInfoV3 {
    // === 与 v2 相同 ===
    pub id: *const c_char,
    pub name: *const c_char,
    pub version: *const c_char,
    pub author: *const c_char,
    pub description: *const c_char,
    pub config_count: u32,
    pub configs: *const ConfigItem,
    pub grid: GridRequest,

    // === v3 新增 ===
    /// 输入事件掩码（位组合）
    pub input_mask: u32,
}
unsafe impl Sync for PluginInfoV3 {}

pub const INPUT_KEYBOARD: u32 = 1 << 0;
pub const INPUT_CLIPBOARD: u32 = 1 << 1;
```

### 3.7 v3 导出函数

| 函数 | 签名 | 说明 |
|------|------|------|
| `plugin_abi_version` | `() -> u32` | 返回 3 |
| `plugin_get_info` | `() -> *const PluginInfoV3` | 返回 v3 元信息 |
| `plugin_init` | `(HostApi) -> i32` | 1=成功, 0=不支持, -1=失败 |
| `plugin_fetch` | `(mask: u32) -> bool` | 返回是否需要重绘 |
| `plugin_render` | `(target, rect, dpi_scale)` | 在给定区域内自绘 |
| `plugin_keyboard_hook` | `(KeyEvent) -> bool` | 可选，true=拦截 |
| `plugin_clipboard_event` | `(ClipboardEvent)` | 可选 |
| `plugin_config_update` | `(key, value) -> bool` | 复用 v2 |
| `plugin_shutdown` | `()` | 复用 v2 |

### 3.8 plugin_render 契约

```rust
pub type PluginRenderFn = unsafe extern "C" fn(
    target: *const HostTarget,  // 透传给 HostRenderApi 各函数
    rect: *const f32,           // [left, top, right, bottom] 物理像素
    dpi_scale: f32,             // DPI 缩放（逻辑→物理）
);
```

**调用时序**：

```
1. host: BeginDraw()
2. host: Clear(透明)
3. 对每个 PlacedTile:
   - V1Text/V2Text: host 自行绘制
   - Custom:
     a. host: PushAxisAlignedClip(tile.rect)       // 裁剪防越界
     b. host: catch_unwind { plugin_render(...) }  // 错误隔离
     c. host: PopAxisAlignedClip()
4. host: EndDraw()
5. host: UpdateLayeredWindow()
```

**约束**：
- 插件不得调用 BeginDraw/EndDraw（宿主已管理）
- 插件只能在 rect 范围内绘制，越界被裁掉
- 插件用 init 时保存的 HostRenderApi 调用绘制函数
- plugin_render 必须在 16ms 内返回（60fps），超时宿主记录警告

---

## 4. 宿主侧实现

### 4.1 PluginHandleV3

```rust
pub struct PluginHandleV3 {
    library: Library,
    info: SafePluginInfo,
    fetch_fn: PluginFetchV3Fn,       // (mask) -> bool
    render_fn: PluginRenderFn,       // (target, rect, dpi_scale)
    keyboard_hook_fn: Option<PluginKeyboardHookFn>,
    clipboard_event_fn: Option<PluginClipboardEventFn>,
    config_update_fn: Option<PluginConfigUpdateFn>,
    shutdown_fn: Option<PluginShutdownFn>,
    mask: AtomicU32,
    grid: GridRequest,
    input_mask: u32,
}
```

实现 `PluginCollector`：
- `collect()` 返回 `Metric::V3(V3Marker)`，V3Marker 只携带 plugin_id
- `Metric::V3` 的 `render()` 返回 `Tile { content: TileContent::Custom { render_fn, plugin_id }, grid }`

### 4.2 TileContent::Custom 扩展

```rust
pub enum TileContent {
    V1Text { ... },
    V2Text { ... },
    Custom {
        render_fn: PluginRenderFn,
        plugin_id: String,
    },
}
```

### 4.3 D2dRenderer 处理 Custom

```rust
TileContent::Custom { render_fn, .. } => {
    let rect = [placed.rect.x as f32, placed.rect.y as f32,
                placed.rect.right() as f32, placed.rect.bottom() as f32];

    // 裁剪防越界
    let clip = D2D_RECT_F { left: rect[0], top: rect[1], right: rect[2], bottom: rect[3] };
    target.PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

    // 错误隔离 + 性能计时
    let start = Instant::now();
    let _ = std::panic::catch_unwind(|| {
        unsafe { render_fn(target_ptr, rect.as_ptr(), dpi_scale) };
    });
    let elapsed = start.elapsed();
    if elapsed.as_millis() > 16 {
        eprintln!("[v3] plugin_render 耗时 {}ms", elapsed.as_millis());
    }

    target.PopAxisAlignedClip();
}
```

### 4.4 HostRenderApi 实现

宿主在 init 时构造一个静态 HostRenderApi 函数表，每个函数内部：

```rust
extern "C" fn draw_text(
    target: *const HostTarget,
    rect: *const f32,
    text: *const c_char,
    font_size: f32,
    color: Color,
    align: u32,
) {
    // 1. 从 target 恢复 ID2D1DCRenderTarget
    // 2. 从 text 读 CString
    // 3. 创建/复用 IDWriteTextFormat（按 font_size 缓存）
    // 4. 创建/复用 ID2D1SolidColorBrush（按 color 缓存）
    // 5. DrawText（启用 ENABLE_COLOR_FONT）
}
```

**资源缓存**：brush 和 text_format 按 (color, font_size) 缓存，避免每帧重建。

### 4.5 全局键盘钩子

**安装时机**：存在任一 v3 插件声明 INPUT_KEYBOARD 时，monitor 线程安装 WH_KEYBOARD_LL。

```rust
unsafe extern "system" fn keyboard_hook_proc(
    code: i32, wparam: WPARAM, lparam: LPARAM,
) -> LRESULT {
    if code == HC_ACTION {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let event = KeyEvent {
            vk: kb.vkCode,
            down: wparam.0 == WM_KEYDOWN || wparam.0 == WM_SYSKEYDOWN,
            modifiers: get_modifiers_state(),
            repeat: (kb.flags & LLKHF_INJECTED) != 0,
        };
        // 按插件加载顺序分发，任一拦截则停止传递
        let mut intercept = false;
        for plugin in v3_plugins_with_keyboard() {
            if plugin.keyboard_hook(&event) {
                intercept = true;
                break;  // 拦截后不再传递给后续插件
            }
        }
        if intercept {
            return LRESULT(1);
        }
    }
    CallNextHookEx(HHOOK(0), code, wparam, lparam)
}
```

**修饰键状态**：`GetAsyncKeyState(VK_*) & 0x8000`。

**超时保护**：钩子回调必须在 LowLevelHooksTimeout（默认 300ms）内返回，插件回调应 <10ms。

### 4.6 剪贴板监听

```rust
// init 时
AddClipboardFormatListener(hwnd);

// window_proc 里
WM_CLIPBOARDUPDATE => {
    let format = EnumClipboardFormats(0);  // 获取当前格式
    for plugin in v3_plugins_with_clipboard() {
        plugin.clipboard_event(&ClipboardEvent { format });
    }
}

// shutdown 时
RemoveClipboardFormatListener(hwnd);
```

这是窗口级监听（非全局钩子），开销极低。

### 4.7 重绘触发

三种触发路径：

1. **定时 tick**（1 秒）：宿主调 `plugin_fetch`，返回 true 则重绘
2. **输入事件后立即重绘**：键盘/剪贴板事件回调后 PostMessage(WM_V3_REQUEST_REDRAW)
3. **插件主动请求**：插件调 `HostApi.request_redraw`，宿主收到后调 fetch 确认再重绘

```rust
WM_V3_REQUEST_REDRAW => {
    // 立即触发一次 fetch + render
    PostMessageW(hwnd, WM_PAINT, WPARAM(0), LPARAM(0));
}
```

---

## 5. 前端适配

### 5.1 插件配置页

v3 复用 v2 的 config_items 机制，配置 UI 无需大改。

### 5.2 插件权限提示

`SafePluginInfo` 增加 `input_mask` 字段，前端根据位标志显示提示：

| input_mask | 提示 |
|------------|------|
| INPUT_KEYBOARD | "此插件需要全局键盘监听权限" |
| INPUT_CLIPBOARD | "此插件需要剪贴板访问权限" |

### 5.3 插件开关页

v3 插件显示为单个开关（与 v2 一致），带 "v3 自绘" 标签区分。

---

## 6. 可行性分析

### 6.1 渲染函数表方案

**可行性**：高。  
纯 C ABI，无版本绑定。六个函数覆盖两个目标插件的全部需求（文本、矩形、线、圆、位图）。未来扩展只需追加函数，旧插件不受影响。

**性能**：每帧跨 DLL 调用约 10-20 次（画 3-5 个元素），每次约 0.1μs，总计 <5μs，可忽略。

### 6.2 剪贴板 Ctrl+V 遍历

**可行性**：中（交互复杂）。

**流程**：
1. Ctrl 按下 → 进入待命状态
2. V 按下 → 钩子拦截，进入遍历模式，显示 tile
3. V 再按下 → 拦截，栈指针下移
4. Ctrl 释放 → 退出遍历，写回剪贴板，SendInput 模拟 Ctrl+V

**风险**：模拟 Ctrl+V 可能被安全软件拦截。  
**对策**：SendInput + 50ms 延迟确保剪贴板写入完成。

### 6.3 音乐播放器

**可行性**：中。

**音频库选择**：用 `cpal`（底层 WASAPI 绑定）直接访问音频流，`symphonia` 解码（支持 MP3/WAV/FLAC/OGG），`rustfft` 做 FFT（纯 Rust）。

**DLL 体积**：预计增加 2-3MB（cpal + symphonia + rustfft）。

**示波器刷新**：插件起 30fps 定时器线程，通过 `request_redraw` 驱动重绘。

---

## 7. 实施计划

### 阶段 1：ABI 定义 + 宿主渲染基础

- [ ] `monitor_plugin_abi/src/v3.rs`：定义所有 v3 结构体和函数指针类型
- [ ] `GridRequest::is_valid` 扩展支持 cols=3
- [ ] `HostApi` 扩展 render_api / create_bitmap / destroy_bitmap / request_redraw
- [ ] `plugin_handle.rs`：新增 PluginHandleV3 + load_v3
- [ ] `engine/mod.rs`：TileContent::Custom 扩展
- [ ] `engine/render/d2d.rs`：Custom 分支调 plugin_render + catch_unwind + 计时
- [ ] `HostRenderApi` 六个函数实现 + brush/text_format 缓存

### 阶段 2：输入事件管道

- [ ] `monitor/mod.rs`：WH_KEYBOARD_LL 钩子安装/卸载 + 分发
- [ ] `monitor/mod.rs`：AddClipboardFormatListener + WM_CLIPBOARDUPDATE
- [ ] `monitor/mod.rs`：WM_V3_REQUEST_REDRAW 处理

### 阶段 3：前端适配

- [ ] `SafePluginInfo` 增加 input_mask 字段
- [ ] 前端插件卡片显示 v3 权限提示
- [ ] 前端配置页适配 v3

### 阶段 4：剪贴板插件

- [ ] `clipboard_plugin/`：新 crate
- [ ] 剪贴板监听：WM_CLIPBOARDUPDATE → 文字/文件/图像三种内容入栈
- [ ] Ctrl+V 遍历：WH_KEYBOARD_LL 拦截 + SendInput 模拟粘贴
- [ ] D2D 自绘：文本预览 + 文件图标 + 图像缩略图 + 栈位置指示器
- [ ] 配置项：stack_size、preview_lines

### 阶段 5：音乐播放器插件

- [ ] `music_player_plugin/`：新 crate
- [ ] cpal + symphonia 音频播放 + PCM 采样
- [ ] 全局快捷键：播放/暂停/上一首/下一首/音量
- [ ] D2D 自绘：歌名 + 进度条 + 示波器（wave/spectrum）
- [ ] 配置项：music_dir、快捷键、示波器模式

---

## 8. 风险与对策

| 风险 | 影响 | 对策 |
|------|------|------|
| 渲染函数表功能不足 | 插件无法实现某些效果 | 六个函数覆盖当前需求；后续可追加 |
| 钩子回调超时 | 钩子被系统移除 | 插件回调 <10ms，禁止 IO |
| 安全软件误报键盘记录器 | 用户体验差 | 剪贴板监听用 FormatListener 而非钩子 |
| 模拟 Ctrl+V 失败 | 粘贴不生效 | SendInput + 50ms 延迟 |
| 音频库体积大 | DLL 增加 2-3MB | 用 cpal + symphonia 而非 rodio |
| v3 插件 render panic | taskbar 崩溃 | catch_unwind 隔离 |
| v3 插件渲染越界 | 覆盖其他 tile | PushAxisAlignedClip 强制裁剪 |
| 多 v3 插件按键冲突 | 行为不确定 | 按加载顺序传递，拦截后停止 |

---

## 9. 决策记录

| 决策 | 选择 | 理由 |
|------|------|------|
| 渲染方式 | 渲染函数表 | ABI 稳定、生命周期安全、功能足够 |
| 剪贴板监控 | AddClipboardFormatListener | 窗口级、低开销、不误报 |
| Ctrl+V 遍历 | WH_KEYBOARD_LL 拦截 + SendInput | 唯一可行方案 |
| 音频库 | cpal + symphonia + rustfft | 轻量、纯 Rust、格式支持全 |
| 错误隔离 | catch_unwind | 插件 panic 不影响 taskbar |
| 多插件按键优先级 | 按加载顺序，拦截后停止 | 简单明确 |
| v3 tile 数量 | 每插件 1 个 | 简化设计，如需多 tile v4 再考虑 |
| 鼠标交互 | 不实现 | 当前无需求，taskbar 保持鼠标穿透 |

---

## 附录 A：v3 插件导出函数检查清单

```
必须导出：
  plugin_abi_version() -> 3
  plugin_get_info() -> *const PluginInfoV3
  plugin_init(HostApi) -> i32
  plugin_fetch(mask: u32) -> bool
  plugin_render(target, rect, dpi_scale)
  plugin_shutdown()

可选导出（根据 input_mask）：
  plugin_keyboard_hook(KeyEvent) -> bool    // INPUT_KEYBOARD
  plugin_clipboard_event(ClipboardEvent)    // INPUT_CLIPBOARD
  plugin_config_update(key, value) -> bool  // 有 config_items 时
```

## 附录 B：v3 插件最小骨架

```rust
use monitor_plugin_abi::v3::*;
use std::ffi::{c_char, c_void};
use std::sync::OnceLock;

static RENDER_API: OnceLock<&'static HostRenderApi> = OnceLock::new();

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_abi_version() -> u32 { 3 }

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_get_info() -> *const PluginInfoV3 {
    static INFO: PluginInfoV3 = PluginInfoV3 {
        id: c"demo_v3".as_ptr(),
        name: c"V3 Demo".as_ptr(),
        version: c"0.1.0".as_ptr(),
        author: c"Creat.wu".as_ptr(),
        description: c"v3 自绘插件示例".as_ptr(),
        config_count: 0,
        configs: std::ptr::null(),
        grid: GridRequest::CELL_2X2,
        input_mask: 0,
    };
    &INFO
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_init(host: *const HostApi) -> i32 {
    let host = unsafe { &*host };
    let _ = RENDER_API.set(unsafe { &*host.render_api });
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_fetch(_mask: u32) -> bool { true }

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_render(
    target: *const HostTarget,
    rect: *const f32,
    _dpi_scale: f32,
) {
    let api = RENDER_API.get().unwrap();
    let r = unsafe { &*rect };

    // 画一个红色矩形
    if let Some(fill_rect) = api.fill_rect {
        let rect_arr = [r[0], r[1], r[2], r[3]];
        fill_rect(target, rect_arr.as_ptr(), 0xFFFF0000); // 红色
    }

    // 画文字
    if let Some(draw_text) = api.draw_text {
        let text = c"Hello v3\0".as_ptr();
        let text_rect = [r[0], r[1], r[2], r[3]];
        draw_text(target, text_rect.as_ptr(), text, 12.0, 0xFFFFFFFF, TEXT_ALIGN_CENTER);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_shutdown() {}
```
