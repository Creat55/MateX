import { invoke } from '@tauri-apps/api/core'

// ====== 类型定义（与后端 SafePluginInfo / SafeMetricInfo / SafeConfigItem 对齐） ======
// 单人项目不搞前后端分离 View 层，前端直接消费后端 Safe* 结构。
export interface SafeMetricInfo {
  id: string
  name: string
  description: string
  enabled: boolean
}

// v2 插件自定义配置项
// kind: 0=text, 1=number, 2=select
export interface SafeConfigItem {
  key: string
  label: string
  kind: number
  default_value: string
  /** SELECT 候选值：稳定机器标识，提交/保存时必须原样使用，禁止当作显示文本 */
  options: string[]
  /** 与 options 按下标平行的显示标签（后端已按当前语言翻译）；缺省时用 options 当 label */
  option_labels?: string[]
  description: string
}

export interface SafePluginInfo {
  id: string
  name: string
  version: string
  author: string
  description: string
  abi_version: number
  metrics: SafeMetricInfo[]
  config_items: SafeConfigItem[]
  /** v3 输入事件掩码（位组合：1=键盘钩子，2=剪贴板监听）。v1/v2 为 0。 */
  input_mask: number
}

// ====== 类型定义（与后端 config.rs DisplayState 对齐） ======
export interface DisplayState {
  // 历史/占位字段（前端不直接调，但需保留以保证整体回写完整）
  window_x: number
  window_y: number
  window_height: number

  // 字体与颜色
  font_size: number
  font_family: string
  text_color: string
  label_color: string
  warn_color: string
  danger_color: string
  warn_level: number
  danger_level: number

  // 任务栏内位置偏移
  window_height_offset: number
  window_x_offset: number
  window_y_offset: number

  // 单元格尺寸
  cell_width: number
  label_width: number
  label_gap: number
  value_width: number
  cell_height: number
  cell_gap_x: number
  cell_gap_y: number

  /** 任务栏定位模式：'icons' | 'tray' */
  position_mode: string
}

/**
 * 把任意颜色字符串规范化为 `#RRGGBB`（6 位大写 hex）。
 *
 * 后端 hex_to_colorref 用 u32::from_str_radix(hex, 16) 解析，如果传入
 * `#RRGGBBAA`（8 位带 alpha），alpha 位会被误当 R 的高位，颜色错乱。
 * 所以前端在写入 DisplayState 前必须规范化为 6 位。
 *
 * 规则：
 *   - `#rgb`        → `#RRGGBB`（每位重复）
 *   - `#rrggbb`     → `#RRGGBB`（转大写）
 *   - `#rrggbbaa`   → `#RRGGBB`（丢弃 alpha）
 *   - 非法格式      → `#FFFFFF`（兜底白色）
 */
export function normalizeHexColor(input: string): string {
  let s = input.trim().replace(/^#/, '')
  if (s.length === 3) {
    s = s.split('').map((c) => c + c).join('')
  }
  if (s.length === 8) {
    s = s.slice(0, 6) // 丢弃 alpha
  }
  if (s.length !== 6 || !/^[0-9a-fA-F]{6}$/.test(s)) {
    return '#FFFFFF'
  }
  return '#' + s.toUpperCase()
}

// ====== 类型定义（与后端 AppInfo 对齐） ======
export interface AppInfo {
  name: string
  version: string
  identifier: string
  description: string
  authors: string
}

// ====== API 封装 ======
export function getPlugins(): Promise<SafePluginInfo[]> {
  return invoke<SafePluginInfo[]>('get_plugins')
}

// 读取所有 v2 插件已保存的配置（plugin_id → config_key → value）
export function getPluginConfigs(): Promise<Record<string, Record<string, string>>> {
  return invoke<Record<string, Record<string, string>>>('get_plugin_configs')
}

// 修改单个插件配置项，后端会立即推送给插件并落盘
export function setPluginConfig(pluginId: string, key: string, value: string): Promise<void> {
  return invoke<void>('set_plugin_config', { pluginId, key, value })
}

// ====== v2 插件文字对齐（宿主维护，不传给插件）======
// 返回 plugin_id → align（"left" | "center" | "right"）
export function getPluginAlignments(): Promise<Record<string, string>> {
  return invoke<Record<string, string>>('get_plugin_alignments')
}

export function setPluginAlignment(pluginId: string, align: string): Promise<void> {
  return invoke<void>('set_plugin_alignment', { pluginId, align })
}

/** 查询插件加载阶段收集到的错误信息（DLL 找到了但加载失败，如依赖缺失/ABI 不匹配） */
export function getPluginLoadErrors(): Promise<string[]> {
  return invoke<string[]>('get_plugin_load_errors')
}

export function getMetricEnabled(): Promise<Record<string, boolean>> {
  return invoke<Record<string, boolean>>('get_metric_enabled')
}

export function setMetricEnabled(metrics: Record<string, boolean>): Promise<void> {
  return invoke<void>('set_metric_enabled', { metrics })
}

// ---- DisplayState ----
export function getDisplayState(): Promise<DisplayState> {
  return invoke<DisplayState>('get_display_state')
}

export function setDisplayState(newState: DisplayState): Promise<void> {
  return invoke<void>('set_display_state', { newState })
}

// ---- 开机自启 ----
export function getAutostartEnabled(): Promise<boolean> {
  return invoke<boolean>('get_autostart_enabled')
}

export function setAutostartEnabled(enabled: boolean): Promise<void> {
  return invoke<void>('set_autostart_enabled', { enabled })
}

// ---- 应用信息 ----
export function getAppInfo(): Promise<AppInfo> {
  return invoke<AppInfo>('get_app_info')
}

// ---- 打开用户配置目录 ----
export function openConfigDir(): Promise<void> {
  return invoke<void>('open_config_dir')
}

// ---- 多语言（前后端共用 lang/ 目录下的 JSON 翻译文件）----

/** 查询当前界面语言（小写 locale，如 "zh-cn"） */
export function getLanguage(): Promise<string> {
  return invoke<string>('get_language')
}

/** 切换界面语言：更新后端 I18nManager + 落盘 settings.json */
export function setLanguage(locale: string): Promise<void> {
  return invoke<void>('set_language', { locale })
}

/**
 * 获取指定 locale 下所有插件的翻译（含降级）。
 * 返回：plugin_name → (flat_key → value)
 * 前端需自行 unflatten（按 `.` 拆分为嵌套对象）并合并到 vue-i18n messages。
 */
export function getI18nTranslations(locale: string): Promise<Record<string, Record<string, string>>> {
  return invoke<Record<string, Record<string, string>>>('get_i18n_translations', { locale })
}

/** 语言选择器数据：可用 locale 列表 + 系统语言 */
export interface LocaleOptions {
  locales: string[]
  system_locale: string
}

/** 获取语言选择器数据（可用 locale 列表 + 系统语言） */
export function getLocaleOptions(): Promise<LocaleOptions> {
  return invoke<LocaleOptions>('get_locale_options')
}

