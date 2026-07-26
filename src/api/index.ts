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
  options: string[]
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

// ---- 桌面伴侣可见性（托盘开/关 + 关于页开关共用，落地到 settings.json）----
export function getPetVisible(): Promise<boolean> {
  return invoke<boolean>('get_pet_visible')
}

export function setPetVisible(visible: boolean): Promise<void> {
  return invoke<void>('set_pet_visible', { visible })
}

// ---- 应用信息 ----
export function getAppInfo(): Promise<AppInfo> {
  return invoke<AppInfo>('get_app_info')
}

// ---- 打开用户配置目录 ----
export function openConfigDir(): Promise<void> {
  return invoke<void>('open_config_dir')
}

// ---- 桌面伴侣：鼠标穿透控制（Rust 后台巡逻犬 + AABB 碰撞）----
// 前端上报伴侣矩形（逻辑像素，相对 pet 窗口）+ 拖拽标志
// Rust 每 30ms 用 Win32 GetCursorPos+ScreenToClient 检测鼠标位置翻转穿透
// 拖拽中 dragging=true，巡逻犬强制不穿透，保证 startDragging 持续接收事件
export function updatePetBounds(
  x: number,
  y: number,
  width: number,
  height: number,
  dragging: boolean,
): Promise<void> {
  return invoke<void>('update_pet_bounds', { x, y, width, height, dragging })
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

// ====== 桌面伴侣（VRM 3D + AI）类型与 API ======
// 与后端 config.rs PetConfig / pet/motion_store.rs MotionCapabilities 等结构对齐。
// api_key 为空字符串表示走 demo 模式（仅本地动作，不调用 AI）。

/** AI 服务提供商配置（OpenAI 兼容：DeepSeek / OpenAI / 其他） */
export interface PetAiProvider {
  /** API Base URL（不含 /chat/completions 后缀） */
  api_base: string
  /** API Key（Bearer token），空字符串表示未配置，走 demo 模式 */
  api_key: string
  /** 模型名（如 "deepseek-chat" / "gpt-4o-mini"） */
  model: string
}

/** 桌面伴侣人设配置 */
export interface PetPersona {
  /** 桌面伴侣显示名（在聊天回复中自称） */
  name: string
  /** 问候语（demo 模式下用作"你好"的回复） */
  greeting: string
  /** AI 聊天的 system prompt */
  system_prompt: string
}

/** 桌面伴侣完整配置（持久化在 settings.json 的 "pet" 字段下） */
export interface PetConfig {
  ai: PetAiProvider
  persona: PetPersona
  /** 当前使用的 VRM 模型名（对应 resources/pet/models/<model_name>.vrm） */
  model_name: string
  /** 渲染缩放（直接乘到 vrm.scene.scale，1.0 = 原始尺寸，0.5 = 50%） */
  scale: number
  /** 窗口位置（物理像素，屏幕坐标）。(0, 0) = 未初始化，首次启动自动定位到左下角 */
  position_x: number
  position_y: number
}

/** 已生成的动作元信息（前端展示用） */
export interface AuthoredMotionInfo {
  motion_id: string
  name: string
  file: string
  duration: number
  fade_in: number
  fade_out: number
}

/** 模型动作能力（前端 capabilities 接口返回） */
export interface MotionCapabilities {
  available: boolean
  /** "demo" | "provider" */
  mode: string
  group: string
  max_prompt_length: number
  builtin_motions: AuthoredMotionInfo[]
  authored_motions: AuthoredMotionInfo[]
}

/** 聊天历史消息 */
export interface HistoryMessage {
  /** "user" | "assistant" */
  role: string
  content: string
}

/** 聊天结果 */
export interface ChatResult {
  reply: string
  emotion: string
  /** "demo" | "provider" */
  mode: string
}

/** AI 动作生成结果 */
export interface GenerateMotionResult {
  motion_id: string
  name: string
  duration: number
  message: string
  unsupported: boolean
}

/** 桌面伴侣动作请求事件载荷（pet-motion-request 事件） */
export interface PetMotionRequest {
  motion_name: string
  duration: number
  /** 0=恢复先前动作，1=清空回 idle */
  restore_policy: number
}

// ---- 桌面伴侣配置 ----
export function getPetConfig(): Promise<PetConfig> {
  return invoke<PetConfig>('get_pet_config')
}

export function setPetConfig(newConfig: PetConfig): Promise<void> {
  return invoke<void>('set_pet_config', { newConfig })
}

/** 列出所有可用的 VRM 模型（来自 resources/pet/models/） */
export function getPetModels(): Promise<string[]> {
  return invoke<string[]>('get_pet_models')
}

/** 获取当前模型的动作能力 */
export function getPetCapabilities(): Promise<MotionCapabilities> {
  return invoke<MotionCapabilities>('get_pet_capabilities')
}

/**
 * 获取桌面伴侣 .vrm 模型文件路径。
 * 返回 resources/pet/models/<model_name>.vrm 的绝对路径，
 * 前端需用 convertFileSrc 转为 webview 可加载的 URL。
 */
export function getPetModelUrl(): Promise<string> {
  return invoke<string>('get_pet_model_url')
}

// ---- AI 动作生成 ----
export function petGenerateMotion(prompt: string): Promise<GenerateMotionResult> {
  return invoke<GenerateMotionResult>('pet_generate_motion', { prompt })
}

export function petDeleteMotion(motionId: string): Promise<void> {
  return invoke<void>('pet_delete_motion', { motionId })
}

// ---- 聊天 ----
export function petChat(message: string, history: HistoryMessage[]): Promise<ChatResult> {
  return invoke<ChatResult>('pet_chat', { message, history })
}

// ---- 内部动作触发（前端按钮测试 / 聊天 emotion 触发）----
// restore_policy: 0=恢复先前动作，1=清空回 idle
export function petPlayMotion(motionName: string, duration: number, restorePolicy: number): Promise<number> {
  return invoke<number>('pet_play_motion', { motionName, duration, restorePolicy })
}

/** 保存桌面伴侣窗口位置（拖拽结束后调用） */
export function savePetPosition(x: number, y: number): Promise<void> {
  return invoke<void>('pet_save_position', { x, y })
}
