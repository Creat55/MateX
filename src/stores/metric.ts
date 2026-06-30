import { defineStore } from 'pinia'
import { ref } from 'vue'
import { getPlugins, setMetricEnabled, type PluginView } from '@/api'

/**
 * metric 开关 store
 *
 * 状态结构：
 *   - plugins：后端返回的插件元信息（含每个 metric 的当前 enabled 状态）
 *   - pending：用户在前端勾选的临时状态，key = `${pluginId}$${metricId}`
 *
 * 保存逻辑：
 *   - 用户勾选只改 pending，不动 plugins
 *   - 点"确定"时把 pending 整体提交给后端，成功后回写 plugins
 *   - 点"取消"/离开页面时丢弃 pending
 */
export const useMetricStore = defineStore('metric', () => {
  const plugins = ref<PluginView[]>([])
  const pending = ref<Record<string, boolean>>({})
  const loading = ref(false)
  const saving = ref(false)

  /** 拉取插件列表 + 当前开关状态，初始化 pending */
  async function load() {
    loading.value = true
    try {
      plugins.value = await getPlugins()
      // 用后端返回的 enabled 初始化 pending
      const map: Record<string, boolean> = {}
      for (const p of plugins.value) {
        for (const m of p.metrics) {
          map[`${p.id}$${m.id}`] = m.enabled
        }
      }
      pending.value = map
    } finally {
      loading.value = false
    }
  }

  /** 切换某个 metric 的勾选状态（只改 pending） */
  function toggle(pluginId: string, metricId: string, value: boolean) {
    pending.value[`${pluginId}$${metricId}`] = value
  }

  /** 读取某个 metric 在 pending 中的状态 */
  function getEnabled(pluginId: string, metricId: string): boolean {
    return pending.value[`${pluginId}$${metricId}`] ?? false
  }

  /** 是否有未保存的改动 */
  function isDirty(): boolean {
    for (const p of plugins.value) {
      for (const m of p.metrics) {
        if (getEnabled(p.id, m.id) !== m.enabled) return true
      }
    }
    return false
  }

  /** 提交全部 pending 到后端，成功后回写 plugins 的 enabled 字段 */
  async function save() {
    saving.value = true
    try {
      await setMetricEnabled({ ...pending.value })
      // 回写 plugins，让 isDirty 归零
      for (const p of plugins.value) {
        for (const m of p.metrics) {
          m.enabled = getEnabled(p.id, m.id)
        }
      }
    } finally {
      saving.value = false
    }
  }

  /** 丢弃 pending，用 plugins 的 enabled 重置 */
  function reset() {
    const map: Record<string, boolean> = {}
    for (const p of plugins.value) {
      for (const m of p.metrics) {
        map[`${p.id}$${m.id}`] = m.enabled
      }
    }
    pending.value = map
  }

  return { plugins, pending, loading, saving, load, toggle, getEnabled, isDirty, save, reset }
})
