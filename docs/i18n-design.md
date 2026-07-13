# MateX 国际化（i18n）设计与开发计划

> 版本：v1.0 · 2026-07-13
> 状态：设计稿（待评审）

---

## 一、概述

### 1.1 目标

为 MateX 引入多语言支持，覆盖三层用户可见字符串：

1. **Tauri 前端**（Vue3 视图、路由菜单、消息提示、对话框）
2. **后端错误链路**（`AppError` 序列化到前端、致命错误 dialog、托盘菜单、插件加载错误 emit）
3. **D2D 渲染的 monitor**（v1/v2 metric 文本、v3 自绘插件 `draw_text` 文本、DirectWrite localeName）

### 1.2 约束

- **ABI_VERSION 保持不变**（v1=1 / v2=2 / v3=3）。不扩展 ABI 结构体，不新增导出函数。
- **MateX 主程序与每个插件独立维护 i18n 文件**，互不依赖。
- **统一语言源**：`settings.json` 的 `language` 字段为唯一真相源，前端《关于》页面配置。
- **设计尽量简单**：优先用 Rust 常量 + static 指针切换，避免运行时 JSON 解析。
- **回退默认**：插件语言包不全时回退到默认语言（`en-US` 为兜底，`zh-CN` 为当前主语言）。

### 1.3 非目标

- 不做右到左（RTL）语言支持。
- 不做日期/时间/数字格式化（由 D2D 按需处理）。
- 不国际化日志输出（`eprintln!` 保持开发语言）。
- 不国际化 `tauri.conf.json` 的 WiX 安装器语言（打包阶段单独处理）。

### 1.4 支持语言

| 语言代码 | 显示名 | 优先级 |
|---|---|---|
| `zh-CN` | 简体中文 | P0（默认） |
| `en-US` | English (US) | P0（兜底） |

等最常用的6种语言

---

## 二、现状调研结论

> 完整调研见会话记录，此处仅列关键结论。

### 2.1 用户可见字符串分布

| 层级 | 位置 | 数量 | 性质 |
|---|---|---|---|
| 前端 | 5 个 .vue + App.vue + router meta | 数百条 | UI 文案 |
| 后端 | `error.rs` `#[error]` | 7 条 | 序列化到前端 |
| 后端 | `lib.rs` dialog/BusinessLogic | 4-5 条 | 致命错误弹窗 |
| 后端 | `tray.rs` | 2 条 | 托盘菜单 |
| 后端 | `plugin_handle.rs` 加载错误 | 4 条 | emit 到前端 |
| 后端 | `tauri.conf.json` 窗口标题 | 2 条 | 窗口标题 |
| 插件 | 6 个插件 PluginInfo name/desc | 12 条 | 插件管理界面 |
| 插件 | 6 个插件 ConfigItem label/desc | 15+ 条 | 配置页 |
| 插件 | v1/v2 MetricValue label/unit | 30+ 条 | 任务栏 |
| 插件 | weather 滚动文案 | 10+ 条 | 任务栏 |
| 插件 | music_player/clipboard 自绘 | 15+ 条 | 任务栏 |

### 2.2 关键硬编码位置

- [src/router/index.ts](file:///h:/work/MateX/src/router/index.ts) — 5 个路由 meta.title
- [src/views/About.vue](file:///h:/work/MateX/src/views/About.vue) — 《关于》页面（语言切换入口将在此）
- [src-tauri/src/error.rs](file:///h:/work/MateX/src-tauri/src/error.rs) — `AppError` 的 `#[error("...")]`
- [src-tauri/src/tray.rs](file:///h:/work/MateX/src-tauri/src/tray.rs) — 托盘菜单
- [src-tauri/src/monitor/taskbar/engine/render/d2d.rs](file:///h:/work/MateX/src-tauri/src/monitor/taskbar/engine/render/d2d.rs) — `w!("zh-CN")` × 3
- [src-tauri/src/monitor/taskbar/engine/render/host_api.rs](file:///h:/work/MateX/src-tauri/src/monitor/taskbar/engine/render/host_api.rs) — `w!("zh-CN")`
- [weather_plugin/src/lib.rs](file:///h:/work/MateX/weather_plugin/src/lib.rs) — `&lang=zh` API 参数 + `weekday_zh()` 等文案函数

### 2.3 ABI 现状

`monitor_plugin_abi` 的 `PluginInfo` / `MetricInfo` / `ConfigItem` / `MetricValue` 字段均为 `*const c_char`，**无 i18n key 字段**。插件返回的字面量直接成为用户可见文本。

### 2.4 难点

1. **v3 自绘插件动态文本**：`music_player`/`clipboard` 通过 `format!` 拼接，无法字段映射。可直接跳过。
2. **后端错误到前端**：`AppError::Serialize` 直接发 `to_string()` 文本，需改为错误码。
3. **wttr.in API 联动**：weather 既要切 API 参数，又要切本地文案。
4. **ABI 兼容**：不能破坏现有插件。

---

## 三、架构设计

### 3.1 整体架构

```
┌─────────────────────────────────────────────────────────────┐
│  settings.json  ←  language: "zh-CN" / "en-US"              │
│         (唯一真相源，PersistenceState.language 字段)         │
└────────────────┬────────────────────────────────────────────┘
                 │
       ┌─────────┼─────────┐
       ▼         ▼         ▼
   ┌───────┐ ┌───────┐ ┌───────────────────┐
   │ 前端  │ │ 后端  │ │ 插件（6 个）       │
   │Vue3   │ │Rust   │ │                   │
   │       │ │       │ │ HostApi.get_config│
   │vue-   │ │错误码 │ │ ("language") 读取 │
   │i18n   │ │映射   │ │ → 切换内部 bundle │
   └───┬───┘ └───┬───┘ └─────────┬─────────┘
       │         │               │
       ▼         ▼               ▼
   src/      src-tauri/     各插件 src/locales/
   locales/  src/locales/   zh-CN.rs / en-US.rs
   zh-CN.ts  zh-CN.rs
   en-US.ts  en-US.rs
```

### 3.2 三层分发机制

#### 层 1：前端（vue-i18n）

- 引入 `vue-i18n@9`
- `src/locales/zh-CN.ts` + `src/locales/en-US.ts`
- `main.ts` 注册 i18n 插件，从后端 `get_language()` 命令读取初始语言
- 所有 .vue 用 `$t('key')` 或 `t('key')` 替换硬编码

#### 层 2：后端（错误码 + 本地化映射）

- `PersistenceState` 新增 `language: String` 字段，默认 `"zh-CN"`
- `AppError` 改造：保留 `#[error]` 但新增 `error_code() -> &str` 方法返回稳定错误码
- 序列化时同时发送 `code` + `message`，前端优先用 `code` 查 `t()` 表
- `tray.rs` / `lib.rs` dialog 文案改为从 `src-tauri/src/locales/` 查表
- D2D `localeName` 改为根据 `language` 动态生成 `PCWSTR`

#### 层 3：插件（独立语言包 + HostApi 传递）

- **不扩展 ABI**，通过 `HostApi.get_config("language")` 让插件在 `plugin_init` 时读取宿主语言
- 每个插件在 `src/locales/` 下维护 `zh-CN.rs` + `en-US.rs`（Rust 常量，`include_str!` 也可）
- 插件用 `static CURRENT_BUNDLE: OnceLock<Mutex<&'static I18nBundle>>` 缓存当前语言包
- `plugin_get_info` / `plugin_fetch` / `plugin_render` 返回的 `*const c_char` 指向当前 bundle 的字段
- 语言切换时宿主重新调用 `plugin_init`（已有机制，无需新增 ABI 函数）

### 3.3 回退策略

**两级回退**：

1. **插件级回退**：插件未提供当前语言包时，回退到 `en-US`（兜底默认）。
2. **字段级回退**：插件提供了当前语言包但某字段缺失时，回退到 `en-US` 同字段；再缺失则返回空字符串（避免 panic）。

```rust
// 插件内部回退逻辑
impl I18nBundle {
    fn lookup(&self, key: &str) -> &'static str {
        self.fields.get(key)
            .or_else(|| EN_US.fields.get(key))
            .copied()
            .unwrap_or("")
    }
}
```

### 3.4 语言切换流程

```
用户在《关于》页面切换语言
    │
    ▼
前端调 set_language("en-US") 命令
    │
    ▼
后端：
  1. 更新 PersistenceState.language 并写 settings.json
  2. 更新 vue-i18n locale（前端响应式刷新）
  3. 更新 D2D text_format 的 localeName（重建 text_format）
  4. 更新托盘菜单文案
  5. 对每个已加载插件重新调用 plugin_init（传入新 language via HostApi.get_config）
  6. 触发 monitor 重新 fetch + layout + reposition
    │
    ▼
前端：
  - vue-i18n 响应式刷新所有 $t() 文案
  - 重新加载插件列表（get_plugins）刷新插件名/配置项 label
```

---

## 四、前端 i18n 详细设计

### 4.1 依赖

```bash
pnpm add vue-i18n@9
```

### 4.2 目录结构

```
src/
├── locales/
│   ├── index.ts          # i18n 实例创建 + 导出
│   ├── zh-CN.ts          # 中文语言包
│   └── en-US.ts          # 英文语言包
├── main.ts               # 注册 i18n 插件
└── ...
```

### 4.3 语言包结构

按模块组织 key，便于维护：

```ts
// src/locales/zh-CN.ts
export default {
  common: {
    save: '保存',
    cancel: '取消',
    undo: '撤销',
    confirm: '确定',
    ok: '确定',
    fail: '失败',
  },
  menu: {
    pet: '桌宠',
    metrics: '指标开关',
    plugins: '插件配置',
    display: '窗口调整',
    about: '关于',
  },
  about: {
    title: '关于',
    subtitle: '应用信息与偏好设置',
    preferences: '偏好设置',
    autoStart: '开机自动启动',
    autoStartDesc: '登录系统时自动启动 MateX',
    configFile: '配置文件',
    configDir: '用户配置目录',
    openDir: '打开目录',
    openDirDesc: '打开资源管理器并定位到 settings.json 所在目录，可手动备份或编辑配置',
    language: '界面语言',
    languageDesc: '切换 MateX 界面语言（即时生效）',
    builtWith: '使用 Tauri · Rust · Vue 构建',
    msg: {
      autoStartEnabled: '已启用开机自启',
      autoStartDisabled: '已关闭开机自启',
      dirOpened: '已打开配置目录',
      loadFailed: '加载失败：{msg}',
      setFailed: '设置失败：{msg}',
      openFailed: '打开失败：{msg}',
    },
  },
  display: {
    title: '窗口调整',
    subtitle: '调整任务栏窗口的位置、单元格、字体与颜色（保存后实时生效）',
    // ... 其他字段
  },
  // ... 其他模块
  error: {
    // 后端错误码映射（见 §5.3）
    io: 'IO 错误: {msg}',
    tauri: 'Tauri 内部错误: {msg}',
    winapi: 'Windows API 错误: {msg}',
    startup: '启动错误：{msg}',
    business: '业务逻辑错误: {msg}',
    plugin: '插件错误：{msg}',
    pluginLoad: '载入插件错误：{msg}',
  },
}
```

### 4.4 i18n 实例

```ts
// src/locales/index.ts
import { createI18n } from 'vue-i18n'
import zhCN from './zh-CN'
import enUS from './en-US'

export const i18n = createI18n({
  legacy: false,           // Composition API 模式
  locale: 'zh-CN',         // 默认，启动时从后端读取覆盖
  fallbackLocale: 'en-US', // 兜底
  messages: { 'zh-CN': zhCN, 'en-US': enUS },
})

export function setLocale(lang: string) {
  i18n.global.locale.value = lang
}
```

```ts
// src/main.ts
import { i18n } from './locales'
const app = createApp(App)
app.use(createPinia())
app.use(router)
app.use(i18n)
app.mount('#app')
```

### 4.5 启动时同步语言

```ts
// App.vue onMounted
import { invoke } from '@tauri-apps/api/core'
import { setLocale } from '@/locales'

onMounted(async () => {
  const lang = await invoke<string>('get_language')
  setLocale(lang)
})
```

### 4.6 路由 meta.title 国际化

```ts
// router/index.ts
const routes = [
  { path: '/about', meta: { titleKey: 'menu.about' }, component: () => import('@/views/About.vue') },
  // ...
]
```

侧边栏渲染时用 `t(route.meta.titleKey)` 替代直接读 `meta.title`。

### 4.7 《关于》页面语言切换器

在 [About.vue](file:///h:/work/MateX/src/views/About.vue) "偏好设置" 区块新增语言选择：

```vue
<NCard :title="t('about.language')">
  <NRadioGroup :value="lang" @update:value="onLangChange">
    <NRadioButton value="zh-CN">简体中文</NRadioButton>
    <NRadioButton value="en-US">English</NRadioButton>
  </NRadioGroup>
  <p class="desc">{{ t('about.languageDesc') }}</p>
</NCard>
```

```ts
async function onLangChange(lang: string) {
  await invoke('set_language', { lang })
  setLocale(lang)  // 前端即时刷新
  // 后端会触发插件重载 + monitor 重绘
}
```

### 4.8 字体标签国际化

[DisplaySettings.vue](file:///h:/work/MateX/src/views/DisplaySettings.vue) 的 `fontOptions` 含中文标签（"微软雅黑"等），改为 key：

```ts
const fontOptions = [
  { value: 'Microsoft YaHei', labelKey: 'display.fonts.yahei' },
  // ...
]
```

---

## 五、后端 i18n 详细设计

### 5.1 配置扩展

```rust
// src-tauri/src/config.rs
#[derive(Debug, Serialize, Deserialize)]
pub struct PersistenceState {
    pub display: DisplayState,
    pub metric: MetricEnabledState,
    pub plugin_configs: PluginConfigs,
    #[serde(default = "default_language")]
    pub language: String,  // 新增
}

fn default_language() -> String {
    "zh-CN".to_string()
}
```

### 5.2 Tauri 命令

```rust
// src-tauri/src/lib.rs
#[tauri::command]
fn get_language(state: State<'_, Mutex<PersistenceState>>) -> String {
    state.lock().unwrap().language.clone()
}

#[tauri::command]
fn set_language(
    lang: String,
    state: State<'_, Mutex<PersistenceState>>,
    app: AppHandle,
) -> Result<(), AppError> {
    // 1. 校验
    if !["zh-CN", "en-US"].contains(&lang.as_str()) {
        return Err(AppError::BusinessLogic(format!("unsupported language: {}", lang)));
    }
    // 2. 持久化
    {
        let mut s = state.lock().unwrap();
        s.language = lang.clone();
        s.save()?;
    }
    // 3. 更新托盘菜单
    crate::tray::update_menu(&app, &lang)?;
    // 4. 重新初始化插件（让插件读取新语言）
    crate::monitor::reload_plugins(&app)?;
    // 5. 触发 monitor 重绘
    crate::monitor::request_refresh(&app);
    Ok(())
}
```

### 5.3 错误码改造

**核心思路**：`AppError` 序列化时同时输出 `code` + `message`，前端优先用 `code` 查 i18n 表。

```rust
// src-tauri/src/error.rs
#[derive(Debug, Error)]
pub enum AppError {
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("Tauri 内部错误: {0}")]
    Tauri(#[from] tauri::Error),
    // ... 其他变体保持 #[error] 用于日志
}

impl AppError {
    /// 稳定错误码，前端据此查 i18n 表
    pub fn code(&self) -> &'static str {
        match self {
            AppError::Io(_) => "error.io",
            AppError::Tauri(_) => "error.tauri",
            AppError::WinApi(_) => "error.winapi",
            AppError::StartupFailed(_) => "error.startup",
            AppError::BusinessLogic(_) => "error.business",
            AppError::PluginError(_) => "error.plugin",
            AppError::PluginLoadError(_) => "error.pluginLoad",
        }
    }
}

#[derive(Serialize)]
struct ErrorPayload {
    code: &'static str,
    message: String,  // 后端本地化文本（兜底，前端不用）
}

impl Serialize for AppError {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        ErrorPayload {
            code: self.code(),
            message: self.to_string(),
        }.serialize(s)
    }
}
```

前端统一错误处理：

```ts
// src/api/error.ts
import { i18n } from '@/locales'

export function localizeError(err: unknown): string {
  if (typeof err === 'object' && err !== null && 'code' in err) {
    const { code, message } = err as { code: string; message: string }
    // 有 code 优先查 i18n，缺失则回退到后端 message
    const t = i18n.global.t(code, { msg: message })
    return t === code ? message : t  // t 找不到 key 时返回 key 本身
  }
  return String(err)
}
```

### 5.4 后端本地化（tray / dialog）

后端需要少量本地化文案（托盘菜单、致命错误 dialog），单独维护：

```rust
// src-tauri/src/locales.rs
pub struct LocaleBundle {
    pub tray_show: &'static str,
    pub tray_quit: &'static str,
    pub fatal_title: &'static str,
    pub fatal_plugin_init: &'static str,  // "插件管理器初始化失败，程序即将退出。\n错误信息: {msg}"
    pub fatal_service: &'static str,      // "任务栏监控服务启动失败！..."
}

pub static ZH_CN: LocaleBundle = LocaleBundle {
    tray_show: "打开设置",
    tray_quit: "退出程序",
    fatal_title: "致命错误",
    fatal_plugin_init: "插件管理器初始化失败，程序即将退出。\n错误信息: {msg}",
    fatal_service: "任务栏监控服务启动失败！\n错误信息: {msg}\n请检查系统权限或是否有其他程序占用。",
};

pub static EN_US: LocaleBundle = LocaleBundle {
    tray_show: "Open Settings",
    tray_quit: "Quit",
    fatal_title: "Fatal Error",
    fatal_plugin_init: "Plugin manager initialization failed. The program will exit.\nError: {msg}",
    fatal_service: "Taskbar monitor service failed to start!\nError: {msg}\nPlease check system permissions or if another program is occupying it.",
};

pub fn bundle(lang: &str) -> &'static LocaleBundle {
    match lang {
        "zh-CN" => &ZH_CN,
        _ => &EN_US,
    }
}
```

[tray.rs](file:///h:/work/MateX/src-tauri/src/tray.rs) 改造：

```rust
pub fn update_menu(app: &AppHandle, lang: &str) -> Result<(), AppError> {
    let b = crate::locales::bundle(lang);
    // 重建菜单项
    let show = MenuItem::with_id(app, "show", b.tray_show, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", b.tray_quit, true, None::<&str>)?;
    // ...
}
```

### 5.5 D2D localeName 动态化

```rust
// src-tauri/src/monitor/taskbar/engine/render/d2d.rs
fn ensure_text_format(&mut self) -> Result<(), AppError> {
    // 从配置读取当前语言
    let locale_wide: Vec<u16> = self.current_language
        .encode_utf16().chain(std::iter::once(0)).collect();
    let locale_pcwstr = PCWSTR(locale_wide.as_ptr());

    let format = unsafe {
        self.dwrite.CreateTextFormat(
            family_pcwstr, None,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            font_size_dip,
            locale_pcwstr,  // 替代 w!("zh-CN")
        )?
    };
    // ...
}
```

`D2dRenderer` 新增 `current_language: String` 字段，语言切换时设值并触发 `text_format_sig` 失效（强制重建）。

### 5.6 窗口标题

[tauri.conf.json](file:///h:/work/MateX/src-tauri/tauri.conf.json) 窗口标题改为运行时设置：

```rust
// 启动时
let title = match lang.as_str() {
    "zh-CN" => "MateX 配置",
    _ => "MateX Settings",
};
window.set_title(title)?;
```

---

## 六、插件 i18n 详细设计

### 6.1 设计原则

- **每个插件独立维护语言包**，编译时嵌入二进制（`include_str!` 或 Rust 常量）。
- **不扩展 ABI**：通过 `HostApi.get_config("language")` 让插件读取宿主语言。
- **插件内部用 static 指针切换**：`plugin_get_info` 返回的 `*const c_char` 指向当前语言的 `&'static str`。
- **语言切换时宿主重新调 `plugin_init`**：已有机制，无需新增 ABI 函数。

### 6.2 语言包结构

每个插件在 `src/locales/` 下维护：

```
music_player_plugin/
└── src/
    └── locales/
        ├── mod.rs        # I18nBundle 定义 + 当前 bundle 切换
        ├── zh_cn.rs      # 中文常量
        └── en_us.rs      # 英文常量
```

```rust
// music_player_plugin/src/locales/mod.rs
use std::sync::{Mutex, OnceLock};

pub struct I18nBundle {
    pub plugin_name: &'static str,
    pub plugin_desc: &'static str,
    pub config_labels: &'static [&'static str],  // 顺序对应 CONFIG_ITEMS
    pub config_descs: &'static [&'static str],
    pub render_no_device: &'static str,          // "🎵 无音频设备"
    pub render_loading: &'static str,            // "🎵 加载中..."
    pub render_no_music: &'static str,           // "🎵 无音乐"
    pub render_unplayable: &'static str,         // "🎵 无法播放"
    pub render_config_dir: &'static str,         // "请在设置中配置音乐目录"
    pub render_corrupted: &'static str,          // "音频文件可能已损坏"
    pub osc_options: &'static [&'static str],    // ["off", "wave", "spectrum"]
}

pub mod zh_cn;
pub mod en_us;

static CURRENT: OnceLock<Mutex<&'static I18nBundle>> = OnceLock::new();

pub fn init(lang: &str) {
    let bundle = match lang {
        "zh-CN" => &zh_cn::BUNDLE,
        _ => &en_us::BUNDLE,  // 兜底
    };
    *CURRENT.get_or_init(|| Mutex::new(bundle)).lock().unwrap() = bundle;
}

pub fn current() -> &'static I18nBundle {
    CURRENT.get()
        .map(|m| *m.lock().unwrap())
        .unwrap_or(&en_us::BUNDLE)  // 未初始化时兜底
}
```

```rust
// music_player_plugin/src/locales/zh_cn.rs
use super::I18nBundle;

pub static BUNDLE: I18nBundle = I18nBundle {
    plugin_name: "音乐播放器",
    plugin_desc: "简易音乐播放器，全局快捷键控制，实时示波器",
    config_labels: &["音乐目录", "包含子目录", "随机播放", "播放/暂停", "下一首", "上一首", "音量+", "音量-", "示波器"],
    config_descs: &[
        "扫描此目录下的音频文件（mp3/wav/flac/ogg）",
        "勾选后递归扫描子目录下的音频文件",
        "勾选后下一首随机选择，否则按列表顺序播放",
        // ...
    ],
    render_no_device: "🎵 无音频设备",
    render_loading: "🎵 加载中...",
    render_no_music: "🎵 无音乐",
    render_unplayable: "🎵 无法播放",
    render_config_dir: "请在设置中配置音乐目录",
    render_corrupted: "音频文件可能已损坏",
    osc_options: &["off", "wave", "spectrum"],  // 选项值保持英文（与配置存储一致）
};
```

```rust
// music_player_plugin/src/locales/en_us.rs
use super::I18nBundle;

pub static BUNDLE: I18nBundle = I18nBundle {
    plugin_name: "Music Player",
    plugin_desc: "Simple music player with global hotkeys and real-time oscilloscope",
    config_labels: &["Music Directory", "Include Subdirs", "Shuffle Play", "Play/Pause", "Next", "Previous", "Volume Up", "Volume Down", "Oscilloscope"],
    config_descs: &[
        "Scan audio files in this directory (mp3/wav/flac/ogg)",
        // ...
    ],
    render_no_device: "🎵 No audio device",
    render_loading: "🎵 Loading...",
    render_no_music: "🎵 No music",
    render_unplayable: "🎵 Unplayable",
    render_config_dir: "Please configure music directory in settings",
    render_corrupted: "Audio file may be corrupted",
    osc_options: &["off", "wave", "spectrum"],
};
```

### 6.3 插件初始化改造

```rust
// music_player_plugin/src/lib.rs
use crate::locales;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn plugin_init(host: *const monitor_plugin_abi::HostApi) -> i32 {
    // ... 原有初始化 ...

    // 读取宿主语言并初始化 i18n bundle
    let lang = read_config_string(host_v3, "language").unwrap_or_else(|| "en-US".to_string());
    locales::init(&lang);

    // ... 其余初始化 ...
    1
}
```

**关键**：宿主在 `set_language` 时会重新调用 `plugin_init`，插件会重新读 `language` 并切换 bundle。

### 6.4 PluginInfo 动态化

原 `static INFO: PluginInfoV3` 的 `name`/`description` 字段指向字面量，改为指向当前 bundle：

```rust
// 旧：static INFO 指向字面量
// 新：plugin_get_info 每次构造，字段指向 current() bundle 的 &'static str

#[unsafe(no_mangle)]
pub extern "C" fn plugin_get_info() -> *const PluginInfoV3 {
    static INFO: OnceLock<PluginInfoV3> = OnceLock::new();
    // 注意：首次调用时根据当前 bundle 构造，语言切换后需重建
    // 方案：用 Mutex<PluginInfoV3> 或在 plugin_init 时重建
    INFO.get_or_init(|| PluginInfoV3 {
        id: PLUGIN_ID.as_ptr(),
        name: locales::current().plugin_name.as_ptr(),
        version: PLUGIN_VERSION.as_ptr(),
        author: PLUGIN_AUTHOR.as_ptr(),
        description: locales::current().plugin_desc.as_ptr(),
        config_count: CONFIG_ITEMS.len() as u32,
        configs: CONFIG_ITEMS.as_ptr(),
        grid: GridRequest { rows: 2, cols: 2 },
        input_mask: INPUT_KEYBOARD,
    })
}
```

**注意**：`OnceLock` 只初始化一次，语言切换后 bundle 变了但 `INFO` 仍指向旧 bundle。需要改为 `Mutex<PluginInfoV3>` 并在 `plugin_init` 时重建，或用 `static mut` + `plugin_init` 时重写。

**推荐方案**：用 `Mutex<Option<PluginInfoV3>>`，`plugin_init` 时重建：

```rust
static INFO: Mutex<Option<PluginInfoV3>> = Mutex::new(None);
static CONFIG_ITEMS_OWNED: Mutex<Option<Vec<ConfigItem>>> = Mutex::new(None);  // label/description 需动态

#[unsafe(no_mangle)]
pub extern "C" fn plugin_get_info() -> *const PluginInfoV3 {
    // 返回当前 INFO 的指针（plugin_init 时已重建）
    let guard = INFO.lock().unwrap();
    guard.as_ref().unwrap() as *const _
}
```

由于 `ConfigItem` 的 `label`/`description` 也要本地化，`CONFIG_ITEMS` 也需从 `static` 改为 `Mutex<Vec<ConfigItem>>`，在 `plugin_init` 时根据当前 bundle 重建。

### 6.5 v1/v2 插件 MetricValue 本地化

v1 插件（nvml/sysinfo/amdgpu）的 `MetricValue.label`/`unit` 在 `plugin_fetch` 时构造，直接从 bundle 取：

```rust
// nvml_plugin/src/lib.rs
fn collect_gpu_usage() -> MetricValue {
    MetricValue {
        metric_id: c"gpu_usage".as_ptr(),
        label: locales::current().label_gpu_usage.as_ptr(),  // "GPU：" 或 "GPU: "
        value: ...,
        decimals: 0,
        unit: locales::current().unit_percent.as_ptr(),      // "%"（通用）
        level: ...,
    }
}
```

`MetricInfo` 的 `name`/`description` 同样改为 `plugin_init` 时从 bundle 构造 owned 版本。

### 6.6 v3 自绘文本本地化

[music_player_plugin/src/lib.rs](file:///h:/work/MateX/music_player_plugin/src/lib.rs) 的 `plugin_render` 中所有 `draw_text` 文本改为从 bundle 取：

```rust
let b = locales::current();
let text = if no_device { b.render_no_device }
    else if is_loading { b.render_loading }
    else if no_music { b.render_no_music }
    else if unplayable { b.render_unplayable }
    else { &current_title };

api.draw_text(text.as_ptr() as *const c_char, ...);
```

### 6.7 weather_plugin API 语言联动

[weather_plugin/src/lib.rs](file:///h:/work/MateX/weather_plugin/src/lib.rs) 的 wttr.in 请求参数根据当前语言切换：

```rust
fn wttr_lang(lang: &str) -> &'static str {
    match lang {
        "zh-CN" => "zh",
        "en-US" => "en",
        _ => "en",
    }
}

let url = format!("https://wttr.in/{}?format=j1&lang={}", city, wttr_lang(&current_lang));
```

`weekday_zh()` / `hour_to_period()` 等文案函数改为从 bundle 取：

```rust
pub static ZH_CN: I18nBundle = I18nBundle {
    weekdays: &["星期一", "星期二", "星期三", "星期四", "星期五", "星期六", "星期日"],
    periods: &["上午", "下午", "傍晚", "夜间"],
    loading: "⏳ 加载中",
    no_data: "天气暂无",
    tomorrow: "明日 {temp}°C {emoji}",
};
```

---

## 七、ABI 兼容性

### 7.1 不破坏 ABI 的保证

本方案**完全不改 ABI 结构体**：

- `PluginInfo` / `MetricInfo` / `ConfigItem` / `MetricValue` 字段不变
- 不新增 `plugin_set_locale` 等导出函数
- `ABI_VERSION_V1/V2/V3` 保持 1/2/3

### 7.2 语言传递机制

通过现有 `HostApi.get_config` 函数传递 `language` 配置项：

```
宿主 set_language("en-US")
  → 写 settings.json
  → 调用插件 plugin_init
    → 插件调 host.get_config("language") → "en-US"
    → 插件切换内部 bundle
    → 插件重建 PluginInfo / ConfigItem / MetricInfo（owned 版本）
  → 宿主重新调 plugin_get_info 获取新语言版本
  → 宿主触发 monitor 重绘
```

### 7.3 宿主侧 get_config 实现

```rust
// src-tauri/src/monitor/plugin_manager/host_api.rs
unsafe extern "C" fn get_config(key: *const c_char) -> *const c_char {
    let key = unsafe { CStr::from_ptr(key).to_string_lossy() };
    match key.as_ref() {
        "language" => {
            // 返回当前语言（从 PersistenceState 读取，泄漏 CString 保持指针有效）
            let lang = current_language();
            CString::into_raw(CString::new(lang).unwrap())
        }
        _ => std::ptr::null(),  // 其他配置项走原逻辑
    }
}
```

**注意**：现有 `get_config` 返回的指针所有权需明确（是否由插件释放）。若现有约定是"插件不释放"，则宿主需缓存语言字符串避免重复泄漏。

---

## 八、实施计划

### 8.1 阶段划分

| 阶段 | 目标 | 涉及文件 | 优先级 |
|---|---|---|---|
| P0-1 | 前端 i18n 基础设施 | locales/ + main.ts + router | 高 |
| P0-2 | 后端配置 + 命令 | config.rs + lib.rs | 高 |
| P0-3 | 《关于》页语言切换器 | About.vue | 高 |
| P0-4 | 前端文案全量替换 | 5 个 .vue + App.vue | 高 |
| P1-1 | 后端错误码改造 | error.rs + 前端 error.ts | 中 |
| P1-2 | 后端本地化（tray/dialog） | locales.rs + tray.rs + lib.rs | 中 |
| P1-3 | D2D localeName 动态化 | d2d.rs + host_api.rs | 中 |
| P2-1 | 插件 i18n 框架 | 抽取公共模式到各插件 | 中 |
| P2-2 | v1 插件本地化 | nvml/sysinfo/amdgpu | 中 |
| P2-3 | v2 插件本地化 | weather（含 API 联动） | 中 |
| P2-4 | v3 插件本地化 | music_player/clipboard | 中 |
| P3 | 测试与完善 | 全量回归 + en-US 校对 | 低 |

### 8.2 详细任务

#### P0-1：前端 i18n 基础设施

- [ ] `pnpm add vue-i18n@9`
- [ ] 创建 `src/locales/index.ts` + `zh-CN.ts` + `en-US.ts`（先空壳）
- [ ] `main.ts` 注册 i18n 插件
- [ ] `App.vue` onMounted 调 `get_language` 同步初始语言

#### P0-2：后端配置 + 命令

- [ ] `config.rs` `PersistenceState` 新增 `language` 字段（`#[serde(default)]`）
- [ ] `lib.rs` 新增 `get_language` / `set_language` Tauri 命令并注册
- [ ] `set_language` 内部触发：托盘更新 + 插件重载 + monitor 重绘

#### P0-3：《关于》页语言切换器

- [ ] `About.vue` 新增语言选择 NCard
- [ ] 调 `set_language` 命令 + 前端 `setLocale`
- [ ] 验证即时切换效果

#### P0-4：前端文案全量替换

- [ ] `zh-CN.ts` 补全所有 key（按模块：common/menu/about/display/metrics/plugins）
- [ ] `en-US.ts` 对应翻译
- [ ] 5 个 .vue + App.vue 逐个替换硬编码为 `$t('key')`
- [ ] router meta.title → meta.titleKey
- [ ] useMessage 文案替换
- [ ] 字体标签替换

#### P1-1：后端错误码改造

- [ ] `error.rs` 新增 `code()` 方法 + `ErrorPayload` 序列化
- [ ] `src/api/error.ts` 实现 `localizeError`
- [ ] 前端所有 catch 块改用 `localizeError`

#### P1-2：后端本地化

- [ ] 创建 `src-tauri/src/locales.rs`
- [ ] `tray.rs` 菜单文案从 bundle 取
- [ ] `lib.rs` dialog 文案从 bundle 取
- [ ] `plugin_handle.rs` 加载错误消息考虑本地化（或保持错误码形式）

#### P1-3：D2D localeName 动态化

- [ ] `D2dRenderer` 新增 `current_language` 字段
- [ ] `ensure_text_format` 用动态 locale
- [ ] `host_api.rs` thread_local 同步
- [ ] 语言切换时使 `text_format_sig` 失效

#### P2-1：插件 i18n 框架

- [ ] 确定 `I18nBundle` 结构模板（各插件可自定义字段）
- [ ] 确定 `static CURRENT: OnceLock<Mutex<&'static I18nBundle>>` 模式
- [ ] 确定 `plugin_init` 时读取 `language` 并初始化 bundle 的流程
- [ ] 确定 `PluginInfo`/`ConfigItem` 从 static 改为 owned + Mutex 的改造模式

#### P2-2：v1 插件本地化

- [ ] nvml_plugin：创建 locales/ + 改造 PluginInfo/MetricInfo/MetricValue
- [ ] sysinfo_plugin：同上
- [ ] amdgpu_plugin：同上

#### P2-3：v2 插件本地化

- [ ] weather_plugin：创建 locales/ + 改造 ConfigItem + 滚动文案 + wttr.in API lang 参数

#### P2-4：v3 插件本地化

- [ ] music_player_plugin：创建 locales/ + 改造 PluginInfo/ConfigItem/自绘文本
- [ ] clipboard_plugin：同上

#### P3：测试与完善

- [ ] 切换语言后全量回归（前端 + monitor + 插件配置页 + 任务栏文本）
- [ ] en-US 翻译校对（建议母语审校）
- [ ] 边界测试：插件未提供 en-US 时回退正常
- [ ] 重启后语言保持

---

## 九、风险与对策

### 9.1 ABI 兼容性风险

**风险**：`PluginInfo` 从 static 改为 owned + Mutex 可能影响 FFI 安全。

**对策**：
- `plugin_get_info` 返回的指针指向 `Mutex` 内部的 `&PluginInfoV3`，宿主在调用后立即复制所需字段（现有 `ffi_str()` 已这么做）。
- 确保 `Mutex` 不会在宿主读取期间被重新锁定（单线程调用保证）。
- 用 `OnceLock<Mutex<PluginInfoV3>>` 避免 `static mut`。

### 9.2 语言切换时序风险

**风险**：`set_language` 触发插件重载 + monitor 重绘，若时序不当可能闪现旧语言。

**对策**：
- 先更新后端配置 → 再重载插件 → 再触发重绘 → 最后前端 `setLocale`。
- 前端 `setLocale` 放最后，确保后端数据已就绪。
- monitor 重绘用 `WM_V3_LAYOUT_CHANGED` 机制异步触发，避免阻塞 UI。

### 9.3 get_config 指针所有权风险

**风险**：`HostApi.get_config("language")` 返回的 `*const c_char` 所有权未明确。

**对策**：
- 宿主侧缓存语言字符串为 `static CString`，避免每次调用都泄漏。
- 或约定 `get_config` 返回的指针在下次 `get_config` 调用前有效（插件需立即复制）。
- 现有 `get_config` 实现需审查并统一所有权约定。

### 9.4 翻译质量风险

**风险**：en-US 翻译可能不准确（技术术语、UI 习惯）。

**对策**：
- P0 阶段先用机翻占位，P3 阶段母语审校。
- 关键术语统一（如 "taskbar" / "monitor" / "plugin"）。
- 建立术语表（可选 `docs/i18n-glossary.md`）。

### 9.5 weather_plugin API 联动风险

**风险**：wttr.in 的 `&lang=` 参数支持的语言有限，可能与 MateX 支持的语言不匹配。

**对策**：
- `wttr_lang()` 函数做映射，不支持的语言回退到 `en`。
- 天气描述文本始终从 wttr.in API 获取（已本地化），MateX 自身的文案（星期/时段/占位）独立维护。

### 9.6 字体回退风险

**风险**：切换到 en-US 后，D2D localeName 改为 "en-US"，可能影响中文字符显示（若字体不含中文）。

**对策**：
- 保持字体族不变（"Microsoft YaHei" 同时支持中英文）。
- localeName 仅影响 DirectWrite 的字体回退顺序，不强制改变当前字体。
- 测试验证：en-US 下中文文件名（如歌名）仍正常显示。

---

## 十、决策记录

### 10.1 为什么不扩展 ABI 加 i18n_key 字段？

**考虑**：在 `PluginInfo`/`ConfigItem` 等结构体新增 `i18n_key` 字段，宿主统一查找本地化文案。

**否决理由**：
1. 破坏 `ABI_VERSION` 稳定性（项目硬约束）。
2. 宿主需维护所有插件的翻译文件，违反"每个插件独立维护 i18n"原则。
3. v3 自绘动态文本（`draw_text` 参数）无法用 key 表达。
4. 增加宿主复杂度（需实现翻译查找引擎）。

**采用方案**：插件自治，通过 `get_config("language")` 传递语言，插件内部切换 bundle。

### 10.2 为什么用 Rust 常量而非 JSON 语言包？

**考虑**：插件 `locales/zh-CN.json` + 运行时 `serde_json` 解析。

**否决理由**：
1. 运行时解析开销（虽小但不必要）。
2. 失去编译期类型检查。
3. 需引入 `serde_json` 依赖（部分插件当前无此依赖）。
4. 字段缺失时运行时才发现。

**采用方案**：Rust `static` 常量 + `I18nBundle` 结构体，编译期保证字段完整。

### 10.3 为什么用 en-US 而非 zh-CN 作为兜底默认？

**考虑**：zh-CN 是当前主语言，用户基数大。

**否决理由**：
1. 国际化惯例：en-US 作为 lingua franca 兜底。
2. 未来扩展其他语言时，en-US 更通用。
3. 强制插件必须提供 en-US（即使简陋），保证最小可用性。

**采用方案**：`en-US` 为兜底默认，`zh-CN` 为当前主语言。插件缺失当前语言时回退到 en-US。

### 10.4 为什么不新增 plugin_set_locale 导出函数？

**考虑**：新增 `plugin_set_locale(lang: *const c_char)` 导出函数，语言切换时宿主调用。

**否决理由**：
1. 破坏 `ABI_VERSION` 稳定性。
2. 现有 `plugin_init` 已足够（重新调用即可重新读语言）。
3. 新增函数增加插件开发负担。

**采用方案**：复用 `plugin_init`，语言切换时宿主重新调用所有插件的 `plugin_init`。

### 10.5 为什么错误处理用错误码而非后端本地化？

**考虑**：后端引入 `fluent` / `rust-i18n` crate，直接在 Rust 侧本地化错误消息。

**否决理由**：
1. 后端本地化需引入额外依赖 + 翻译文件。
2. 错误消息最终都发往前端显示，前端已有 i18n 基础设施。
3. 错误码方案更灵活（前端可按需格式化、加链接、加操作建议）。

**采用方案**：后端返回 `code` + `message`，前端用 `code` 查 i18n 表，缺失时回退到 `message`。

---

## 十一、附录

### 11.1 前端 i18n key 命名规范

- 按模块分组：`common` / `menu` / `about` / `display` / `metrics` / `plugins` / `error`
- 小驼峰：`autoStartEnabled`、`openDirDesc`
- 嵌套不超过 3 层：`about.msg.loadFailed`

### 11.2 插件 i18n 字段命名规范

- 插件级：`plugin_name` / `plugin_desc`
- 配置级：`config_labels` / `config_descs`（数组，顺序对应 `CONFIG_ITEMS`）
- 指标级（v1/v2）：`metric_labels` / `metric_descs` / `metric_value_labels` / `metric_units`
- 渲染级（v3）：`render_xxx`（按场景命名）

### 11.3 语言代码规范

遵循 [BCP 47](https://www.rfc-editor.org/rfc/rfc5646)：

- `zh-CN`：简体中文
- `en-US`：美式英语
- 未来扩展：`ja-JP`、`ko-KR`、`zh-TW` 等

### 11.4 参考文档

- [v3-abi-design.md](file:///h:/work/MateX/docs/v3-abi-design.md) — v3 ABI 设计（本方案复用 `plugin_init` 机制）
- [vue-i18n 官方文档](https://vue-i18n.intlify.dev/) — 前端 i18n 实现
- [DirectWrite localeName](https://learn.microsoft.com/en-us/windows/win32/api/dwrite/nf-dwrite-idwritetextformat-setlocalename) — D2D 字体回退机制
