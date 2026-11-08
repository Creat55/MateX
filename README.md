# Mate∞（MateInfinity）

Mate∞（MateInfinity）是 Windows 桌面任务栏监控工具：把 CPU、GPU、内存、网络、天气等指标以单元格形式直接绘制在任务栏空白区，常驻显示、不抢焦点，功能按插件扩展。

技术栈为 Tauri 2 + Rust + Vue 3。Rust 侧负责 Win32 分层窗口（`WS_EX_LAYERED / TOOLWINDOW / TOPMOST / NOACTIVATE`）、Direct2D 渲染、插件宿主与配置持久化；Vue 侧只负责设置界面。

与常见的悬浮窗或托盘监控工具不同，监控条定位在任务栏内、与图标区和托盘区互不覆盖：不依赖托盘图标才能显示，托盘图标只作为打开设置、恢复监控条和退出程序的备用入口；关闭设置窗口后进程继续驻留。

## 功能概览

插件源码位于 `plugins/`，共 9 个，均以 DLL 形式在运行时加载：

| 插件 | 提供的能力 |
| --- | --- |
| `sysinfo_plugin` | CPU 使用率与温度、内存已用/总量/使用率、网络上下行 |
| `nvml_plugin` | NVIDIA 显卡使用率、温度、显存、功耗（NVML，支持多 GPU） |
| `amdgpu_plugin` | AMD 显卡使用率、温度、总显存、功耗（ADL） |
| `weather_plugin` | wttr.in / Open-Meteo 双数据源天气滚动显示 |
| `email_monitor_plugin` | IMAP 新邮件提醒，支持主流邮箱，快捷键打开网页邮箱 |
| `smzdm_plugin` | 什么值得买好价 RSS 推送，快捷键打开购买链接 |
| `mic_camera_monitor` | 麦克风/摄像头被占用时显示占用进程名 |
| `clipboard_plugin` | 剪贴板历史栈，Ctrl+V 连续遍历粘贴；容量、去重窗口、内存预算可配 |
| `music_player_plugin` | 简易音乐播放器（mp3/wav/flac/ogg），全局快捷键控制，任务栏内实时示波器 |

任务栏交互要点：

- **定位**：自动检测任务栏可用区，按 `icons`（Win11 居中图标区左侧）或 `tray`（托盘区左侧）模式嵌入；窗口宽度受可用区限制，不会压住图标、托盘或开始按钮。
- **右键**：弹出原生菜单，包含“打开设置”“隐藏/显示监控条”“退出程序”。
- **左键**：有内容时窗口接收鼠标、不穿透到任务栏；普通区域不触发动作，只有两侧翻页箭头槽会翻页。当前页无内容时整窗 `HTTRANSPARENT`，点击照常交给任务栏。
- **翻页**：内容超出可用宽度时按列分页，窗口两侧出现 `<` / `>` 箭头（首/末页置灰），也可用滚轮翻页（每 120 delta 一页）；翻页只重绘，不重新定位。
- **刷新**：任务栏位置、尺寸、显隐由 WinEvent 事件驱动重定位（另有 5 秒看门狗兜底）；插件数据每秒采集，内容指纹变化时才触发重绘。

## 安装

已发布版本见 [v0.1.0 Release](https://github.com/Creat55/MateX/releases/tag/v0.1.0)，提供 MSI 与 NSIS 两种安装包。

安装包按当前用户安装，无需管理员权限。同一产品名、同一版本的安装包不会自动覆盖已有安装，升级或重装前请先在“应用和功能”中卸载旧版。

## 从源码构建

先决条件：

- Windows 10/11（依赖 Win32 任务栏 API 与 Direct2D）
- Rust 稳定版工具链
- Node.js + pnpm（仓库锁定 `pnpm@11.15.1`）
- WebView2 运行时（Windows 11 自带；Windows 10 需安装 Evergreen Runtime）

克隆必须带子模块，否则 `plugins/` 为空：

```powershell
git clone --recurse-submodules https://github.com/Creat55/MateX.git
```

已有仓库拉取更新后同步子模块：

```powershell
git pull
git submodule update --init --recursive
```

安装前端依赖并构建：

```powershell
pnpm install
node scripts/plugins.mjs build release   # 构建插件 DLL 并同步到 src-tauri/resources/
pnpm build                               # 类型检查 + 前端构建（prebuild 会自动执行上一步）
pnpm tauri build                         # 打包 MSI / NSIS
```

`pnpm build` 的 `prebuild` 与 `pnpm tauri build` 的 `beforeBuildCommand` 都会再次执行插件构建，单独执行 `pnpm tauri build` 也能得到完整产物。本机未安装 `cargo-tauri`，请统一使用 `pnpm tauri` / `pnpm tauri build`。

最低验证标准：在 `src-tauri` 目录执行 `cargo check`；前端在仓库根目录执行 `pnpm build`。

调试构建插件用 `pnpm setup:plugins:dev`（对应 `node scripts/plugins.mjs build debug`）。

## 仓库结构

```text
src-tauri/           宿主程序：Win32 任务栏窗口、Direct2D 渲染、插件宿主、配置持久化
monitor_plugin_abi/  宿主与插件共用的 ABI crate（独立子模块）
plugins/*            9 个业务插件（各自独立的私有仓子模块）
src/                 Vue 3 设置界面（Pinia + naive-ui）
scripts/plugins.mjs  插件构建 / 同步 / 校验的唯一实现
lang/                多语言 JSON，按插件分目录
docs/                设计文档与排障记录
```

`src-tauri/resources/` 下的插件 DLL、`plugins.json` 清单与 `lang/` 副本均为构建产物，已被忽略规则排除，不进入版本库。`plugins.json` 由 `scripts/plugins.mjs` 生成，记录每个插件的 crate、文件名、版本、大小、sha256、构建时间与 profile，并在打包前做一致性校验。

## 插件 ABI

`monitor_plugin_abi` 提供 v1 / v2 / v3 三套长期并存兼容的接口：

- **v1**：`label + value + unit` 指标模式（`nvml`、`sysinfo`、`amdgpu` 使用）。
- **v2**：整文本 `cell_text` 模式（支持 emoji）、插件配置项、m×n 网格申请。
- **v3**：区域自绘模式（插件通过宿主渲染函数表自绘）+ 键盘/剪贴板事件；只有声明输入的插件才会让宿主安装全局键盘钩子或剪贴板监听。

兼容规则：ABI 结构体只允许在末尾追加字段，不调整既有字段顺序与类型；宿主通过可选的 `plugin_info_size` 导出做长度协商，老 DLL 不会越界读取新字段。插件初始化返回 `0` 表示当前系统不支持（如无对应硬件），宿主静默跳过，不视为错误。

## 已知限制

- 左对齐任务栏（`TaskbarAl=0`）与浅色主题下的完整视觉效果未在真机验证；相关结论基于枚举到的控件矩形与调色板切换，未取得真实浅色任务栏截图。
- NSIS 安装包未做逐文件解包核验。
- `MATEINFINITY_TRACE=1` 是受控排障开关：开启后日志写到 exe 同目录 `monitor-trace.log`（可用 `MATEINFINITY_TRACE_FILE` 覆盖路径，超过 2 MiB 自动轮换）；默认关闭时不产生任何日志 IO。旧名 `MATE8_TRACE` / `MATE8_TRACE_FILE` 仍兼容。

## 许可证

仓库当前未包含 LICENSE 文件，许可证待定。
