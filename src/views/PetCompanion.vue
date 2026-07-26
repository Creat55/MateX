<script setup lang="ts">
/**
 * 桌面伴侣设置页
 *
 * 分组（NCard）：
 *   1. 显示：可见性开关（PetUserVisible 单源真相）
 *   2. 角色模型：模型下拉选择
 *   3. 渲染：scale 缩放
 *   4. 人设：name / greeting / system_prompt
 *   5. AI 服务：api_base / api_key / model + 预设按钮
 *   6. 动作管理：builtin + authored 列表，测试/删除/AI 生成
 *   7. 聊天：与桌面伴侣对话（emotion 驱动动作）
 *
 * 保存策略：底部统一保存按钮（与 DisplaySettings 一致），
 *           但可见性 / 模型切换 / 动作测试/生成/删除 立即生效（不走 dirty）。
 */

import { onMounted, onBeforeUnmount, computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { listen } from '@tauri-apps/api/event'
import {
  NCard,
  NSwitch,
  NSpin,
  NButton,
  NSpace,
  NTag,
  NSelect,
  NSlider,
  NInputNumber,
  NInput,
  NEmpty,
  NRadioGroup,
  NRadio,
  useMessage,
} from 'naive-ui'
import { usePetStore } from '@/stores/pet'
import type { AuthoredMotionInfo, HistoryMessage } from '@/api'

const { t } = useI18n()
const message = useMessage()
const store = usePetStore()

const p = computed(() => store.pending)
const caps = computed(() => store.capabilities)

// ---- 模型下拉选项 ----
const modelOptions = computed(() => {
  return store.models.map((m) => ({ label: m, value: m }))
})

// ---- AI 预设 ----
interface Preset { label: string; api_base: string; model: string }
const presets: Preset[] = [
  { label: t('pet_companion.ai_preset_deepseek'), api_base: 'https://api.deepseek.com/v1', model: 'deepseek-chat' },
  { label: t('pet_companion.ai_preset_openai'), api_base: 'https://api.openai.com/v1', model: 'gpt-4o-mini' },
]
function applyPreset(preset: Preset) {
  if (!p.value) return
  p.value.ai.api_base = preset.api_base
  p.value.ai.model = preset.model
}

// ---- 动作测试参数 ----
const testDuration = ref(3)
const testRestore = ref(0) // 0=恢复先前，1=回 idle

// ---- AI 生成 ----
const generatePrompt = ref('')
const generating = ref(false)

// ---- 聊天 ----
const chatInput = ref('')
const chatSending = ref(false)
const chatHistory = ref<HistoryMessage[]>([])
const chatReply = ref('')

// 事件取消监听器收集（onBeforeUnmount 时统一调用）
const unlistenCbs: Array<() => void> = []

onMounted(async () => {
  try {
    await store.loadAll()
    // 首次进入时显示问候语
    if (p.value?.persona.greeting) {
      chatReply.value = p.value.persona.greeting
    }
  } catch (e) {
    message.error(t('toast.pet_config_load_failed', [e]))
  }

  // 监听动作列表变化（生成/删除后后端 emit）
  // 注意：onUnmounted 必须同步调用，不能放在 .then 回调里
  listen('pet-capabilities-changed', () => {
    store.loadCapabilities().catch((e) => {
      message.error(t('toast.pet_capabilities_load_failed', [e]))
    })
  }).then((un) => unlistenCbs.push(un))
})

onBeforeUnmount(() => {
  // 取消所有事件监听
  unlistenCbs.splice(0).forEach((cb) => cb())
})

// =====================================================================
//  事件处理
// =====================================================================

async function handleVisibilityChange(v: boolean) {
  try {
    await store.setVisibility(v)
    message.success(v ? t('toast.pet_shown') : t('toast.pet_hidden'))
  } catch (e) {
    message.error(t('toast.set_failed', [e]))
  }
}

function handleModelChange(name: string) {
  store.setModel(name)
}

async function handleSave() {
  if (!store.dirty) return
  try {
    await store.save()
    message.success(t('toast.pet_config_saved'))
  } catch (e) {
    message.error(t('toast.save_failed', [e]))
  }
}

function handleReset() {
  store.reset()
  message.info(t('toast.undone'))
}

async function handlePlayMotion(motion: AuthoredMotionInfo) {
  try {
    const r = await store.playMotion(motion.motion_id, testDuration.value, testRestore.value)
    if (r === 0) {
      message.success(t('toast.pet_motion_played', [motion.name]))
    } else if (r === 1) {
      message.warning(t('toast.pet_motion_failed', [t('pet_companion.visibility_desc')]))
    } else {
      message.error(t('toast.pet_motion_failed', [motion.motion_id]))
    }
  } catch (e) {
    message.error(t('toast.pet_motion_failed', [e]))
  }
}

async function handleDeleteMotion(motion: AuthoredMotionInfo) {
  try {
    await store.deleteMotion(motion.motion_id)
    message.success(t('toast.pet_motion_deleted', [motion.name]))
  } catch (e) {
    message.error(t('toast.save_failed', [e]))
  }
}

async function handleGenerate() {
  const prompt = generatePrompt.value.trim()
  if (!prompt) return
  if (!store.aiConfigured) {
    message.warning(t('pet_companion.ai_status_demo'))
    return
  }
  generating.value = true
  try {
    const r = await store.generateMotion(prompt)
    if (r.unsupported) {
      message.warning(t('pet_companion.motions_unsupported'))
    } else {
      message.success(t('toast.pet_motion_played', [r.name]))
    }
    generatePrompt.value = ''
  } catch (e) {
    message.error(t('toast.pet_motion_generate_failed', [e]))
  } finally {
    generating.value = false
  }
}

async function handleChatSend() {
  const msg = chatInput.value.trim()
  if (!msg || chatSending.value) return
  chatSending.value = true
  try {
    const userMsg: HistoryMessage = { role: 'user', content: msg }
    const history = [...chatHistory.value, userMsg]
    const r = await store.chat(msg, chatHistory.value)
    chatHistory.value = [...history, { role: 'assistant', content: r.reply }]
    chatReply.value = r.reply
    chatInput.value = ''
    // emotion 驱动动作：立即播放
    if (r.emotion) {
      try {
        await store.playMotion(r.emotion, 0, 0)
      } catch {
        // 动作播放失败不影响聊天
      }
    }
  } catch (e) {
    message.error(t('toast.pet_chat_failed', [e]))
  } finally {
    chatSending.value = false
  }
}

function handleChatClear() {
  chatHistory.value = []
  chatReply.value = p.value?.persona.greeting ?? ''
}

// ---- 字段写入辅助 ----
function setAi(field: 'api_base' | 'api_key' | 'model', v: string) {
  if (p.value) p.value.ai[field] = v
}
function setPersona(field: 'name' | 'greeting' | 'system_prompt', v: string) {
  if (p.value) p.value.persona[field] = v
}
function setTop(field: 'scale', v: number) {
  if (p.value) p.value[field] = v
}

// ---- 缩放百分比转换 ----
// VRM 模型 scale=1.0 为原始尺寸（100%），UI 显示百分比。
const SCALE_BASE = 1.0
/** 实际 scale → 百分比（UI 显示） */
function scaleToPct(scale: number): number {
  return Math.round((scale / SCALE_BASE) * 100)
}
/** 百分比 → 实际 scale（写入 config） */
function pctToScale(pct: number): number {
  return Math.round((pct / 100) * SCALE_BASE * 10000) / 10000
}
</script>

<template>
  <div class="flex flex-col h-full">
    <!-- 顶部标题区 -->
    <div class="flex-between mb-4">
      <div>
        <h2 class="text-xl font-medium m-0">{{ t('pet_companion.title') }}</h2>
        <p class="text-sm text-[var(--n-text-color-3)] mt-1 mb-0">
          {{ t('pet_companion.subtitle') }}
        </p>
      </div>
      <NSpace>
        <NButton quaternary size="small" :disabled="!store.dirty" @click="handleReset">
          {{ t('common.undo') }}
        </NButton>
        <NButton type="primary" size="small" :loading="store.saving" :disabled="!store.dirty" @click="handleSave">
          {{ t('common.save') }}
        </NButton>
      </NSpace>
    </div>

    <!-- 内容区 -->
    <div class="flex-1 overflow-auto pr-1">
      <NSpin :show="store.loading">
        <div class="max-w-2xl flex flex-col gap-4">
          <!-- ==================== 显示 ==================== -->
          <NCard :title="t('pet_companion.visibility_title')" size="small" class="card-shadow">
            <div class="setting-row">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.visibility_title') }}</div>
                <div class="setting-desc">{{ t('pet_companion.visibility_desc') }}</div>
              </div>
              <NSwitch
                :value="store.petVisible"
                :loading="store.petVisibleSaving"
                @update:value="handleVisibilityChange"
              />
            </div>
          </NCard>

          <!-- ==================== 角色模型 ==================== -->
          <NCard :title="t('pet_companion.model_title')" size="small" class="card-shadow">
            <div class="setting-row">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.model_select') }}</div>
                <div class="setting-desc">{{ t('pet_companion.model_desc') }}</div>
              </div>
              <NSelect
                :value="p?.model_name"
                :options="modelOptions"
                size="small"
                class="model-select"
                :placeholder="t('pet_companion.model_empty')"
                @update:value="handleModelChange"
              />
            </div>
          </NCard>

          <!-- ==================== 渲染 ==================== -->
          <NCard :title="t('pet_companion.render_title')" size="small" class="card-shadow">
            <div class="setting-block">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.render_scale') }}</div>
                <div class="setting-desc">{{ t('pet_companion.render_scale_desc') }}</div>
              </div>
              <div class="setting-control-row">
                <NSlider
                  :value="scaleToPct(p?.scale ?? SCALE_BASE)"
                  :min="20"
                  :max="200"
                  :step="5"
                  :format-tooltip="(v: number) => `${v}%`"
                  class="flex-1"
                  @update:value="(v: number) => setTop('scale', pctToScale(v))"
                />
                <NInputNumber
                  :value="scaleToPct(p?.scale ?? SCALE_BASE)"
                  :min="20"
                  :max="200"
                  :step="5"
                  size="small"
                  class="num-input"
                  @update:value="(v: number | null) => setTop('scale', pctToScale(v ?? 100))"
                >
                  <template #suffix>%</template>
                </NInputNumber>
              </div>
            </div>
          </NCard>

          <!-- ==================== 人设 ==================== -->
          <NCard :title="t('pet_companion.persona_title')" size="small" class="card-shadow">
            <div class="setting-block">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.persona_name') }}</div>
                <div class="setting-desc">{{ t('pet_companion.persona_name_desc') }}</div>
              </div>
              <NInput
                :value="p?.persona.name"
                size="small"
                class="text-input"
                @update:value="(v: string) => setPersona('name', v)"
              />
            </div>
            <div class="setting-block">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.persona_greeting') }}</div>
                <div class="setting-desc">{{ t('pet_companion.persona_greeting_desc') }}</div>
              </div>
              <NInput
                :value="p?.persona.greeting"
                size="small"
                class="text-input"
                @update:value="(v: string) => setPersona('greeting', v)"
              />
            </div>
            <div class="setting-block">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.persona_system_prompt') }}</div>
                <div class="setting-desc">{{ t('pet_companion.persona_system_prompt_desc') }}</div>
              </div>
              <NInput
                :value="p?.persona.system_prompt"
                type="textarea"
                :autosize="{ minRows: 3, maxRows: 8 }"
                class="text-input"
                @update:value="(v: string) => setPersona('system_prompt', v)"
              />
            </div>
          </NCard>

          <!-- ==================== AI 服务 ==================== -->
          <NCard :title="t('pet_companion.ai_title')" size="small" class="card-shadow">
            <div class="setting-info" style="margin-bottom: 12px">
              <div class="setting-desc">{{ t('pet_companion.ai_desc') }}</div>
            </div>
            <div class="preset-row">
              <NButton
                v-for="preset in presets"
                :key="preset.label"
                size="small"
                quaternary
                @click="applyPreset(preset)"
              >
                {{ preset.label }}
              </NButton>
              <NTag
                size="small"
                :bordered="false"
                :type="store.aiConfigured ? 'success' : 'default'"
                round
              >
                {{ store.aiConfigured
                  ? t('pet_companion.ai_status_provider')
                  : t('pet_companion.ai_status_demo') }}
              </NTag>
            </div>

            <div class="setting-block">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.ai_api_base') }}</div>
                <div class="setting-desc">{{ t('pet_companion.ai_api_base_desc') }}</div>
              </div>
              <NInput
                :value="p?.ai.api_base"
                size="small"
                class="text-input"
                @update:value="(v: string) => setAi('api_base', v)"
              />
            </div>
            <div class="setting-block">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.ai_api_key') }}</div>
                <div class="setting-desc">{{ t('pet_companion.ai_api_key_desc') }}</div>
              </div>
              <NInput
                :value="p?.ai.api_key"
                type="password"
                show-password-on="click"
                size="small"
                class="text-input"
                :placeholder="t('pet_companion.ai_api_key_placeholder')"
                @update:value="(v: string) => setAi('api_key', v)"
              />
            </div>
            <div class="setting-block">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.ai_model') }}</div>
                <div class="setting-desc">{{ t('pet_companion.ai_model_desc') }}</div>
              </div>
              <NInput
                :value="p?.ai.model"
                size="small"
                class="text-input"
                @update:value="(v: string) => setAi('model', v)"
              />
            </div>
          </NCard>

          <!-- ==================== 动作管理 ==================== -->
          <NCard :title="t('pet_companion.motions_title')" size="small" class="card-shadow">
            <div class="setting-info" style="margin-bottom: 12px">
              <div class="setting-desc">{{ t('pet_companion.motions_desc') }}</div>
            </div>

            <!-- 测试参数 -->
            <div class="setting-block">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.motions_test_duration') }}</div>
              </div>
              <div class="setting-control-row">
                <NSlider
                  v-model:value="testDuration"
                  :min="0"
                  :max="10"
                  :step="0.5"
                  class="flex-1"
                />
                <NInputNumber
                  v-model:value="testDuration"
                  :min="0"
                  :max="10"
                  :step="0.5"
                  size="small"
                  class="num-input"
                />
              </div>
            </div>
            <div class="setting-block">
              <div class="setting-info">
                <div class="setting-title">{{ t('pet_companion.motions_test_restore') }}</div>
              </div>
              <NRadioGroup v-model:value="testRestore">
                <NRadio :value="0">{{ t('pet_companion.motions_restore_resume') }}</NRadio>
                <NRadio :value="1">{{ t('pet_companion.motions_restore_clear') }}</NRadio>
              </NRadioGroup>
            </div>

            <!-- 内置动作 -->
            <div class="motion-section-title">{{ t('pet_companion.motions_builtin') }}</div>
            <div v-if="caps && caps.builtin_motions.length > 0" class="motion-list">
              <div
                v-for="m in caps.builtin_motions"
                :key="m.motion_id"
                class="motion-item"
              >
                <span class="motion-name">{{ m.name }}</span>
                <NTag size="tiny" :bordered="false" round>{{ m.duration.toFixed(1) }}s</NTag>
                <NButton
                  size="tiny"
                  quaternary
                  @click="handlePlayMotion(m)"
                >
                  {{ t('pet_companion.motions_play') }}
                </NButton>
              </div>
            </div>
            <NEmpty v-else size="small" :description="t('pet_companion.motions_empty')" />

            <!-- AI 生成动作 -->
            <div class="motion-section-title">{{ t('pet_companion.motions_authored') }}</div>
            <div v-if="caps && caps.authored_motions.length > 0" class="motion-list">
              <div
                v-for="m in caps.authored_motions"
                :key="m.motion_id"
                class="motion-item"
              >
                <span class="motion-name">{{ m.name }}</span>
                <NTag size="tiny" :bordered="false" round>{{ m.duration.toFixed(1) }}s</NTag>
                <NButton
                  size="tiny"
                  quaternary
                  @click="handlePlayMotion(m)"
                >
                  {{ t('pet_companion.motions_play') }}
                </NButton>
                <NButton
                  size="tiny"
                  quaternary
                  type="error"
                  @click="handleDeleteMotion(m)"
                >
                  {{ t('pet_companion.motions_delete') }}
                </NButton>
              </div>
            </div>
            <NEmpty v-else size="small" :description="t('pet_companion.motions_empty')" />

            <!-- AI 生成新动作 -->
            <div class="motion-section-title">{{ t('pet_companion.motions_generate_title') }}</div>
            <div class="generate-row">
              <NInput
                v-model:value="generatePrompt"
                type="textarea"
                :autosize="{ minRows: 2, maxRows: 4 }"
                :placeholder="t('pet_companion.motions_generate_placeholder')"
                :disabled="!store.aiConfigured || generating"
              />
              <NButton
                type="primary"
                :loading="generating"
                :disabled="!store.aiConfigured || !generatePrompt.trim()"
                @click="handleGenerate"
              >
                {{ generating ? t('pet_companion.motions_generating') : t('pet_companion.motions_generate_btn') }}
              </NButton>
            </div>
            <div v-if="!store.aiConfigured" class="setting-desc" style="margin-top: 8px">
              {{ t('pet_companion.ai_status_demo') }}
            </div>
          </NCard>

          <!-- ==================== 聊天 ==================== -->
          <NCard :title="t('pet_companion.chat_title')" size="small" class="card-shadow">
            <div v-if="chatReply" class="chat-reply">{{ chatReply }}</div>
            <div class="chat-input-row">
              <NInput
                v-model:value="chatInput"
                :placeholder="t('pet_companion.chat_placeholder')"
                :disabled="chatSending"
                @keydown.enter="handleChatSend"
              />
              <NButton
                type="primary"
                :loading="chatSending"
                :disabled="!chatInput.trim()"
                @click="handleChatSend"
              >
                {{ chatSending ? t('pet_companion.chat_sending') : t('pet_companion.chat_send') }}
              </NButton>
              <NButton quaternary :disabled="chatHistory.length === 0" @click="handleChatClear">
                {{ t('pet_companion.chat_clear') }}
              </NButton>
            </div>
            <div v-if="!store.aiConfigured" class="setting-desc" style="margin-top: 8px">
              {{ t('pet_companion.chat_demo_mode') }}
            </div>
          </NCard>
        </div>
      </NSpin>
    </div>
  </div>
</template>

<style scoped>
.setting-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  padding: 4px 0;
}

.setting-block {
  padding: 8px 0;
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.setting-info {
  flex: 1;
  min-width: 0;
}

.setting-title {
  font-size: 14px;
  font-weight: 500;
}

.setting-desc {
  font-size: 12px;
  color: var(--n-text-color-3);
  margin-top: 4px;
  line-height: 1.5;
}

.setting-control-row {
  display: flex;
  align-items: center;
  gap: 12px;
}

.num-input {
  width: 110px;
  flex-shrink: 0;
}

.text-input {
  width: 100%;
}

.model-select {
  width: 220px;
  flex-shrink: 0;
}

.preset-row {
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
  margin-bottom: 12px;
}

.motion-section-title {
  font-size: 13px;
  font-weight: 600;
  margin: 16px 0 8px;
  color: var(--n-text-color-2);
}

.motion-list {
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.motion-item {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 6px 8px;
  border-radius: 6px;
  background: var(--n-color-hover, rgba(0, 0, 0, 0.03));
}

.motion-item:hover {
  background: var(--n-color-hover, rgba(0, 0, 0, 0.06));
}

.motion-name {
  flex: 1;
  font-size: 13px;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}

.generate-row {
  display: flex;
  flex-direction: column;
  gap: 8px;
  align-items: flex-end;
}

.generate-row > :first-child {
  width: 100%;
}

.chat-reply {
  font-size: 13px;
  line-height: 1.6;
  padding: 10px 12px;
  border-radius: 8px;
  background: var(--n-color-hover, rgba(0, 0, 0, 0.03));
  margin-bottom: 10px;
  white-space: pre-wrap;
  word-break: break-word;
}

.chat-input-row {
  display: flex;
  gap: 8px;
  align-items: center;
}

.chat-input-row > :first-child {
  flex: 1;
}
</style>
