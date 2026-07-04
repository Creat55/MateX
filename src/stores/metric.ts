import { defineStore } from 'pinia'
import { ref } from 'vue'
import {
  getPlugins,
  getMetricEnabled,
  setMetricEnabled,
  type SafePluginInfo,
} from '@/api'

/**
 * metric 开关 + 渲染顺序 store（合并版）
 *
 * 核心设计：
 *   后端用 IndexMap<String, bool> 存储 metrics，key 的顺序即渲染顺序。
 *   前端不再需要单独的 order 状态——顺序直接嵌入在 pending 的 key 顺序中。
 *
 *   - pending：Record<string, boolean>，key 插入顺序 = 渲染顺序（已启用项在前）
 *   - orderPending：从 pending 中提取的已启用 key 列表（工作副本，供拖拽 UI 修改）
 *   - savedOrder：load 时的 order 快照，用于 isDirty 比较
 *
 * 保存逻辑：
 *   构建有序对象：先按 orderPending 顺序插入已启用项，再插入未启用项，
 *   整体提交给后端 setMetric_enabled，一次调用同时更新开关 + 顺序。
 */
export const useMetricStore = defineStore('metric', () => {
  const plugins = ref<SafePluginInfo[]>([])
  const pending = ref<Record<string, boolean>>({})
  const orderPending = ref<string[]>([])
  const savedOrder = ref<string[]>([])
  const loading = ref(false)
  const saving = ref(false)

  /** 拉取插件列表 + 已保存的 metrics（含顺序），初始化 pending 和 orderPending */
  async function load() {
    loading.value = true
    try {
      const [pls, metricsMap] = await Promise.all([
        getPlugins(),
        getMetricEnabled(),
      ])
      plugins.value = pls

      // 用后端返回的有序对象初始化 pending（JS 对象保留字符串 key 的插入顺序）
      pending.value = { ...metricsMap }

      // 补充后端配置中尚未收录的新 metric（插件新增的指标）
      for (const p of pls) {
        for (const m of p.metrics) {
          const key = `${p.id}$${m.id}`
          if (!(key in pending.value)) {
            pending.value[key] = m.enabled
          }
        }
      }

      // 从 pending 中提取已启用项作为 orderPending（保留 key 顺序 = 渲染顺序）
      orderPending.value = Object.entries(pending.value)
        .filter(([, v]) => v === true)
        .map(([k]) => k)

      // 保存快照用于 isDirty 比较
      savedOrder.value = [...orderPending.value]
    } finally {
      loading.value = false
    }
  }

  /** 切换某个 metric 的勾选状态（只改 pending + orderPending） */
  function toggle(pluginId: string, metricId: string, value: boolean) {
    const key = `${pluginId}$${metricId}`
    pending.value[key] = value
    if (value) {
      if (!orderPending.value.includes(key)) {
        orderPending.value.push(key)
      }
    } else {
      orderPending.value = orderPending.value.filter((k) => k !== key)
    }
  }

  /** 读取某个 metric 在 pending 中的状态 */
  function getEnabled(pluginId: string, metricId: string): boolean {
    return pending.value[`${pluginId}$${metricId}`] ?? false
  }

  /** 是否有未保存的改动（开关或顺序） */
  function isDirty(): boolean {
    for (const p of plugins.value) {
      for (const m of p.metrics) {
        if (getEnabled(p.id, m.id) !== m.enabled) return true
      }
    }
    if (!arrayEqual(orderPending.value, savedOrder.value)) return true
    return false
  }

  /** 在 orderPending 中把某项上移一位 */
  function moveUp(key: string) {
    const idx = orderPending.value.indexOf(key)
    if (idx > 0) {
      const arr = [...orderPending.value]
      ;[arr[idx - 1], arr[idx]] = [arr[idx], arr[idx - 1]]
      orderPending.value = arr
    }
  }

  /** 在 orderPending 中把某项下移一位 */
  function moveDown(key: string) {
    const idx = orderPending.value.indexOf(key)
    if (idx >= 0 && idx < orderPending.value.length - 1) {
      const arr = [...orderPending.value]
      ;[arr[idx + 1], arr[idx]] = [arr[idx], arr[idx + 1]]
      orderPending.value = arr
    }
  }

  /** 提交全部改动到后端：构建有序 metrics 对象，一次调用同时更新开关 + 顺序 */
  async function save() {
    saving.value = true
    try {
      // 构建有序对象：已启用项按 orderPending 顺序在前，未启用项在后
      const ordered: Record<string, boolean> = {}
      for (const key of orderPending.value) {
        if (pending.value[key] === true) {
          ordered[key] = true
        }
      }
      for (const p of plugins.value) {
        for (const m of p.metrics) {
          const key = `${p.id}$${m.id}`
          if (pending.value[key] !== true) {
            ordered[key] = false
          }
        }
      }
      await setMetricEnabled(ordered)

      // 回写 plugins 的 enabled 字段，让 isDirty 归零
      for (const p of plugins.value) {
        for (const m of p.metrics) {
          m.enabled = getEnabled(p.id, m.id)
        }
      }
      savedOrder.value = [...orderPending.value]
    } finally {
      saving.value = false
    }
  }

  /** 丢弃 pending，用 plugins 的 enabled + savedOrder 重置 */
  function reset() {
    const map: Record<string, boolean> = {}
    for (const p of plugins.value) {
      for (const m of p.metrics) {
        map[`${p.id}$${m.id}`] = m.enabled
      }
    }
    pending.value = map
    // 恢复 orderPending：按 savedOrder 顺序保留仍启用的项，再追加新启用的项
    orderPending.value = savedOrder.value.filter(
      (k) => pending.value[k] === true,
    )
    for (const p of plugins.value) {
      for (const m of p.metrics) {
        const key = `${p.id}$${m.id}`
        if (
          pending.value[key] === true &&
          !orderPending.value.includes(key)
        ) {
          orderPending.value.push(key)
        }
      }
    }
  }

  /** 根据 key 查找 metric 的显示名（plugin.name / metric.name） */
  function keyToLabel(key: string): string {
    const [pid, mid] = key.split('$')
    const p = plugins.value.find((x) => x.id === pid)
    const m = p?.metrics.find((x) => x.id === mid)
    if (p && m) return `${p.name} / ${m.name}`
    return key
  }

  function arrayEqual(a: string[], b: string[]): boolean {
    if (a.length !== b.length) return false
    return a.every((v, i) => v === b[i])
  }

  return {
    plugins,
    pending,
    orderPending,
    loading,
    saving,
    load,
    toggle,
    getEnabled,
    isDirty,
    moveUp,
    moveDown,
    save,
    reset,
    keyToLabel,
  }
})
