/**
 * vue-i18n 前端多语言入口
 *
 * 架构：
 *  - 翻译数据存储在 /lang/{plugin_name}/{locale}.json，由后端 I18nManager 加载
 *  - 前端通过 getI18nTranslations(locale) 从后端拉取（含降级），再 unflatten 合并到 vue-i18n messages
 *  - "main" 插件的翻译放在根级（t('common.save')），其他插件按名称命名空间（t('weather_plugin.xxx')）
 *  - 语言切换：前端调 setLanguage → 后端落盘 → 前端重新拉取翻译 → 更新 vue-i18n locale
 */

import { createI18n, type Composer } from 'vue-i18n'
import { getLanguage, setLanguage, getI18nTranslations } from '@/api'

/**
 * locale → 原生语言名映射（用于语言选择器显示）。
 *
 * 这是国际惯例的显示元数据（每种语言用自身文字书写），不是业务逻辑写死。
 * 未命中的 locale 回退为 locale code 本身（如 "pt-br" → "pt-br"）。
 */
const NATIVE_NAMES: Record<string, string> = {
  'zh-cn': '简体中文',
  'zh-tw': '繁體中文',
  'en-us': 'English',
  'ja-jp': '日本語',
  'ko-kr': '한국어',
  'es-es': 'Español',
  'fr-fr': 'Français',
  'de-de': 'Deutsch',
  'ru-ru': 'Русский',
  'pt-br': 'Português',
}

/** 获取 locale 的原生显示名（未命中返回 locale 本身） */
export function localeNativeName(locale: string): string {
  return NATIVE_NAMES[locale.toLowerCase()] ?? locale
}

const i18n = createI18n({
  legacy: false,
  locale: 'zh-cn',
  fallbackLocale: 'en-us',
  messages: {},
  missingWarn: false,
  fallbackWarn: false,
})

/**
 * 将扁平的 dot-separated key 还原为嵌套对象。
 * { "a.b": "v" } → { a: { b: "v" } }
 */
function unflatten(flat: Record<string, string>): Record<string, any> {
  const result: Record<string, any> = {}
  for (const [key, value] of Object.entries(flat)) {
    const parts = key.split('.')
    let current = result
    for (let i = 0; i < parts.length - 1; i++) {
      if (!current[parts[i]]) current[parts[i]] = {}
      current = current[parts[i]]
    }
    current[parts[parts.length - 1]] = value
  }
  return result
}

/**
 * 从后端翻译表构建 vue-i18n messages。
 * "main" 插件的 key 放在根级，其他插件按 plugin_name 命名空间。
 */
function buildMessages(translations: Record<string, Record<string, string>>): Record<string, any> {
  const messages: Record<string, any> = {}
  for (const [plugin, flatMap] of Object.entries(translations)) {
    const nested = unflatten(flatMap)
    if (plugin === 'main') {
      Object.assign(messages, nested)
    } else {
      messages[plugin] = nested
    }
  }
  return messages
}

/**
 * 从后端加载指定 locale 的翻译并注入 vue-i18n。
 *
 * 同时加载 en-us 兜底消息：vue-i18n 的 fallbackLocale: 'en-us' 需要兜底消息
 * 在场才能生效。如果只加载当前 locale 的消息，任何 key 缺失都会直接显示原始 key
 * 而非走降级链。
 */
async function loadLocaleMessages(locale: string) {
  const translations = await getI18nTranslations(locale)
  const messages = buildMessages(translations)
  i18n.global.setLocaleMessage(locale, messages)

  // 同时加载 en-us 兜底消息（仅加载一次，locale 本身是 en-us 时跳过）
  if (locale !== 'en-us') {
    const fallbackTranslations = await getI18nTranslations('en-us')
    const fallbackMessages = buildMessages(fallbackTranslations)
    i18n.global.setLocaleMessage('en-us', fallbackMessages)
  }
}

function normalizeFrontendLocale(raw: string): string {
  const lower = raw.toLowerCase().replace('_', '-').trim()
  if (!lower) return 'zh-cn'
  if (lower.startsWith('zh-hans') || lower === 'zh-cn' || lower === 'zh-sg' || lower === 'zh') return 'zh-cn'
  if (lower.startsWith('zh-hant') || lower === 'zh-tw' || lower === 'zh-hk' || lower === 'zh-mo') return 'zh-tw'
  if (lower.startsWith('en')) return 'en-us'
  return lower
}

/**
 * 初始化 i18n：从后端加载当前 locale + 翻译表。
 * 在 app.mount 之前调用，确保首帧即有翻译。
 */
export async function initI18n() {
  try {
    const raw = await getLanguage()
    const locale = normalizeFrontendLocale(raw)
    await loadLocaleMessages(locale)
    ;(i18n.global as unknown as Composer).locale.value = locale
  } catch (e) {
    console.error('[i18n] 初始化失败，使用默认语言', e)
  }
}

/**
 * 切换语言：通知后端落盘 → 重新拉取翻译 → 更新 vue-i18n locale
 *
 * 切换完成后派发 DOM 事件 'i18n-language-changed'，让需要重新拉取后端翻译数据的
 * store（如插件配置 store）自动刷新，无需各页面手动处理。
 */
export async function changeLanguage(locale: string) {
  await setLanguage(locale)
  await loadLocaleMessages(locale)
  ;(i18n.global as unknown as Composer).locale.value = locale
  window.dispatchEvent(new CustomEvent('i18n-language-changed', { detail: locale }))
}

export default i18n
