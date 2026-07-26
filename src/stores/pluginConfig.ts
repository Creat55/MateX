import { defineStore } from 'pinia'
import { ref } from 'vue'
import {
  getPlugins,
  getPluginConfigs,
  setPluginConfig,
  type SafePluginInfo,
} from '@/api'

/**
 * v2/v3 插件配置 store
 *
 * 设计要点：
 *   - 关心 abi_version >= 2 的插件（v1 没有 config_items）
 *   - 配置改动即时调用 setPluginConfig（不需要 save 按钮），后端会立即推送给插件并落盘
 *   - 调用成功后同步更新本地 configs 状态，避免下次 load 才生效
 *   - 未保存的 key 读取时回退到 config_items 中的 default_value
 *   - store 不调用 useMessage（naive-ui 要求 useMessage 必须在 NMessageProvider
 *     子树内的 setup 中调用，store 可能在 provider 之外被实例化）
 *     → setValue 返回成功/失败，由组件层负责提示
 */
export const usePluginConfigStore = defineStore('pluginConfig', () => {
  const plugins = ref<SafePluginInfo[]>([])
  const configs = ref<Record<string, Record<string, string>>>({})
  const loading = ref(false)
  const saving = ref(false)

  /** 拉取插件列表 + 已保存配置，只保留 v2/v3 插件 */
  async function load() {
    loading.value = true
    try {
      const [pls, cfgs] = await Promise.all([getPlugins(), getPluginConfigs()])
      plugins.value = pls.filter((p) => p.abi_version >= 2)
      configs.value = cfgs ?? {}
    } finally {
      loading.value = false
    }
  }

  // 语言切换后自动重新拉取（插件 name/description/config label 等需重新翻译）
  if (typeof window !== 'undefined') {
    window.addEventListener('i18n-language-changed', () => {
      load()
    })
  }

  /** 读取某配置值，未保存时返回 config_items 中的 default_value */
  function getValue(pluginId: string, key: string): string {
    const saved = configs.value[pluginId]?.[key]
    if (saved !== undefined) return saved
    const p = plugins.value.find((x) => x.id === pluginId)
    const item = p?.config_items.find((c) => c.key === key)
    return item?.default_value ?? ''
  }

  /**
   * 立即保存单个配置项，并同步本地状态。
   * 返回 true=成功，false=失败。提示由组件层用 useMessage 处理。
   */
  async function setValue(pluginId: string, key: string, value: string): Promise<boolean> {
    saving.value = true
    try {
      await setPluginConfig(pluginId, key, value)
      // 同步更新本地 configs，避免下次 load 才生效
      if (!configs.value[pluginId]) {
        configs.value[pluginId] = {}
      }
      configs.value[pluginId][key] = value
      return true
    } catch {
      return false
    } finally {
      saving.value = false
    }
  }

  /** 判断某值与已保存值是否不同（用于 UI 高亮） */
  function isDirty(pluginId: string, key: string, value: string): boolean {
    const saved = configs.value[pluginId]?.[key]
    if (saved === undefined) {
      // 未保存：与 default_value 比较
      const p = plugins.value.find((x) => x.id === pluginId)
      const item = p?.config_items.find((c) => c.key === key)
      return value !== (item?.default_value ?? '')
    }
    return saved !== value
  }

  return {
    plugins,
    configs,
    loading,
    saving,
    load,
    getValue,
    setValue,
    isDirty,
  }
})
