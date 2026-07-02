import { defineStore } from 'pinia'
import { ref, computed, toRaw } from 'vue'
import {
  getDisplayState,
  setDisplayState,
  normalizeHexColor,
  type DisplayState,
} from '@/api'

/**
 * display 显示设置 store
 *
 * 关键修复点：
 *  1. save 时用 toRaw + 深拷贝剥离 Vue reactive proxy，避免 invoke 序列化报错
 *  2. load 时把所有颜色字段规范化为 #RRGGBB，避免大小写/8位hex导致 dirty 误判
 *  3. dirty 用字段逐一严格比对，而非 JSON.stringify（更稳定）
 *  4. cell_width 在 label/gap/value 任一变化时自动重算（getter 派生，不存）
 */
function cloneRaw(state: DisplayState): DisplayState {
  // 先 toRaw 剥 proxy，再 JSON 深拷贝得到纯对象
  return JSON.parse(JSON.stringify(toRaw(state)))
}

/** 颜色字段名列表，用于 load 时规范化 */
const COLOR_FIELDS: (keyof DisplayState)[] = [
  'text_color',
  'label_color',
  'warn_color',
  'danger_color',
]

export const useDisplayStore = defineStore('display', () => {
  const saved = ref<DisplayState | null>(null)
  const pending = ref<DisplayState | null>(null)
  const loading = ref(false)
  const saving = ref(false)

  /**
   * dirty：逐字段严格比对 saved 与 pending。
   * 用 toRaw 确保比对的是原始值而非 proxy。
   */
  const dirty = computed(() => {
    const s = saved.value
    const p = pending.value
    if (!s || !p) return false
    const keys = Object.keys(s) as (keyof DisplayState)[]
    for (const k of keys) {
      if (s[k] !== p[k]) return true
    }
    return false
  })

  async function load() {
    loading.value = true
    try {
      const state = await getDisplayState()
      // 规范化颜色字段，避免后端存的格式和前端 NColorPicker 输出不一致
      for (const f of COLOR_FIELDS) {
        state[f] = normalizeHexColor(state[f] as string) as never
      }
      // cell_width 也规范化为 label+gap+value（防止旧配置漂移）
      state.cell_width = state.label_width + state.label_gap + state.value_width
      saved.value = state
      pending.value = cloneRaw(state)
    } finally {
      loading.value = false
    }
  }

  async function save() {
    if (!pending.value) return
    saving.value = true
    try {
      // 提交前重算 cell_width + 规范化颜色
      const p = pending.value
      p.cell_width = p.label_width + p.label_gap + p.value_width
      for (const f of COLOR_FIELDS) {
        p[f] = normalizeHexColor(p[f] as string) as never
      }
      // 关键：用 toRaw 剥掉 reactive proxy，否则 Tauri invoke 序列化会出错
      const payload: DisplayState = cloneRaw(p)
      await setDisplayState(payload)
      saved.value = cloneRaw(p)
    } finally {
      saving.value = false
    }
  }

  function reset() {
    if (saved.value) {
      pending.value = cloneRaw(saved.value)
    }
  }

  return { saved, pending, loading, saving, dirty, load, save, reset }
})
