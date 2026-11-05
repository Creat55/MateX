# AGENTS.md

## 项目定位

MateX（产品名 MateInfinity / 品牌名 Mate∞）：Tauri 2 + Rust + Vue 3 的 Windows 桌面任务栏监控工具。
Rust 侧负责 Win32 任务栏窗口、D2D 渲染、插件宿主与配置持久化；Vue 侧负责设置界面。
`monitor_plugin_abi` 是宿主与插件共用的 ABI crate，插件以 DLL 形式在运行时加载。

## 构建与验证

- Rust：在 `src-tauri` 目录执行 `cargo check`（验证通过的最低标准）。
- 前端：仓库根目录执行 `pnpm build`（需要已有 `node_modules`，不自动安装依赖）。
- 插件 DLL：`build.rs` 会把 `target/{debug,release}` 下的插件 DLL 复制到
  `src-tauri/resources`，`resources/lang` 由根目录 `lang/` 同步生成，均属构建产物。
- 验证只做必要范围，不为了让检查通过而放宽 lint/警告。

## 代码约定

- 只用 Windows 原生 API 实现任务栏能力，不引入跨平台替代层。
- 注释与文档使用中文；公共 API 保留英文命名。
- 插件 ABI 结构体只允许在末尾追加字段，不调整既有字段顺序/类型；删除能力时保留字段并降级为 no-op。
- 不擅自重构、不顺手改动无关文件；一次提交只做一件事，可独立回滚。

## 提交规则

- 每一轮修改完成后（编译/验证通过），必须提交并 push 到 GitHub 远端，不要攒批。

## 子模块约定

- 克隆主仓必须带 `--recurse-submodules`，否则插件目录为空。
- `git pull` 后执行 `git submodule update --init --recursive`，保持插件指针与主仓一致。
- 业务插件（`*_plugin`、`mic_camera_monitor`）是独立私有仓的子模块：改动先在插件仓提交并推送，
  再回主仓提交新的子模块指针，避免主仓指针指向不存在的 commit。
- 禁止在主仓根目录使用 `git add -A` / `git add .`：子模块内的构建产物（如 `target/`、`lang/`）
  和工作区临时文件会被误加入索引，只按需 `git add` 具体路径。
