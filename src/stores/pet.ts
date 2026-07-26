import { defineStore } from 'pinia'
import { ref, computed, toRaw } from 'vue'
import {
  getPetConfig,
  setPetConfig,
  getPetModels,
  getPetCapabilities,
  getPetModelUrl,
  petGenerateMotion,
  petDeleteMotion,
  petChat,
  petPlayMotion,
  getPetVisible,
  setPetVisible,
  type PetConfig,
  type MotionCapabilities,
  type HistoryMessage,
  type ChatResult,
  type GenerateMotionResult,
} from '@/api'

/**
 * pet 桌面伴侣 store
 *
 * 设计要点（与 display store 保持一致的风格）：
 *  1. saved / pending 双份：pending 供表单双向绑定，saved 用于 dirty 判定
 *  2. save 时用 toRaw + JSON 深拷贝剥离 Vue reactive proxy，避免 invoke 序列化报错
 *  3. dirty 逐字段严格比对（含嵌套 ai/persona 对象，需 JSON.stringify 比对）
 *  4. capabilities / models 独立加载，配置变化时按需刷新
 *  5. 模型切换时后端会 emit pet-model-changed，Pet.vue 监听后重新加载
 *
 * 状态来源：
 *  - PetConfig：settings.json 的 "pet" 字段（后端 PetState 单源真相）
 *  - petVisible：settings.json 的 "pet_visible" 字段（PetUserVisible AtomicBool）
 *  - capabilities：后端动态计算（builtin + authored 动作列表 + mode）
 *  - models：扫描 resources/pet/models/ 目录
 */
function cloneRaw<T>(v: T): T {
  return JSON.parse(JSON.stringify(toRaw(v)))
}

/** PetConfig 顶层字段名（用于 dirty 逐字段比对） */
const TOP_FIELDS: (keyof PetConfig)[] = ['model_name', 'scale']

export const usePetStore = defineStore('pet', () => {
  // ---- 配置（saved/pending 双份）----
  const saved = ref<PetConfig | null>(null)
  const pending = ref<PetConfig | null>(null)
  const loading = ref(false)
  const saving = ref(false)

  // ---- 可见性（独立于 PetConfig，来自 PetUserVisible AtomicBool）----
  const petVisible = ref(false)
  const petVisibleSaving = ref(false)

  // ---- 模型与动作能力 ----
  const models = ref<string[]>([])
  const capabilities = ref<MotionCapabilities | null>(null)
  const capsLoading = ref(false)

  /**
   * dirty：顶层字段 + 嵌套 ai/persona 对象比对。
   * 嵌套对象用 JSON.stringify 比对最简单稳定（字段少且均为 JSON 可序列化）。
   */
  const dirty = computed(() => {
    const s = saved.value
    const p = pending.value
    if (!s || !p) return false
    for (const k of TOP_FIELDS) {
      if (s[k] !== p[k]) return true
    }
    if (JSON.stringify(s.ai) !== JSON.stringify(p.ai)) return true
    if (JSON.stringify(s.persona) !== JSON.stringify(p.persona)) return true
    return false
  })

  /** AI 是否已配置（api_key 非空） */
  const aiConfigured = computed(() => {
    const p = pending.value
    return !!p && p.ai.api_key.trim().length > 0
  })

  /** 当前模式："demo" | "provider" */
  const mode = computed(() => (aiConfigured.value ? 'provider' : 'demo'))

  /** 加载所有：配置 + 可见性 + 模型列表 + 动作能力 */
  async function loadAll() {
    loading.value = true
    try {
      const [cfg, vis, ms, caps] = await Promise.all([
        getPetConfig(),
        getPetVisible(),
        getPetModels(),
        getPetCapabilities(),
      ])
      saved.value = cfg
      pending.value = cloneRaw(cfg)
      petVisible.value = vis
      models.value = ms
      capabilities.value = caps
    } finally {
      loading.value = false
    }
  }

  /** 仅加载配置（轻量，用于事件触发刷新） */
  async function loadConfig() {
    const cfg = await getPetConfig()
    saved.value = cfg
    pending.value = cloneRaw(cfg)
  }

  /** 仅加载动作能力（生成/删除动作后刷新） */
  async function loadCapabilities() {
    capsLoading.value = true
    try {
      capabilities.value = await getPetCapabilities()
    } finally {
      capsLoading.value = false
    }
  }

  /** 保存配置（提交 pending → 后端 → 同步 saved） */
  async function save() {
    if (!pending.value) return
    saving.value = true
    try {
      const payload: PetConfig = cloneRaw(pending.value)
      await setPetConfig(payload)
      saved.value = cloneRaw(pending.value)
    } finally {
      saving.value = false
    }
  }

  /** 撤销修改：恢复 pending 为 saved */
  function reset() {
    if (saved.value) {
      pending.value = cloneRaw(saved.value)
    }
  }

  // ---- 可见性 ----
  async function setVisibility(v: boolean) {
    petVisibleSaving.value = true
    try {
      await setPetVisible(v)
      petVisible.value = v
    } finally {
      petVisibleSaving.value = false
    }
  }

  // ---- 模型切换 ----
  /** 切换模型（写入 pending，需 save 才生效；save 后后端 emit pet-model-changed） */
  function setModel(name: string) {
    if (pending.value) pending.value.model_name = name
  }

  // ---- 动作测试 / 删除 / 生成 ----
  async function playMotion(motionName: string, duration: number, restorePolicy: number): Promise<number> {
    return petPlayMotion(motionName, duration, restorePolicy)
  }

  async function deleteMotion(motionId: string) {
    await petDeleteMotion(motionId)
    await loadCapabilities()
  }

  async function generateMotion(prompt: string): Promise<GenerateMotionResult> {
    const r = await petGenerateMotion(prompt)
    await loadCapabilities()
    return r
  }

  // ---- 聊天 ----
  async function chat(message: string, history: HistoryMessage[]): Promise<ChatResult> {
    return petChat(message, history)
  }

  // ---- 模型 URL（Pet.vue 加载 VRM 模型用）----
  async function getModelUrl(): Promise<string> {
    return getPetModelUrl()
  }

  return {
    // state
    saved,
    pending,
    loading,
    saving,
    petVisible,
    petVisibleSaving,
    models,
    capabilities,
    capsLoading,
    // getters
    dirty,
    aiConfigured,
    mode,
    // actions
    loadAll,
    loadConfig,
    loadCapabilities,
    save,
    reset,
    setVisibility,
    setModel,
    playMotion,
    deleteMotion,
    generateMotion,
    chat,
    getModelUrl,
  }
})
