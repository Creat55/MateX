<script setup lang="ts">
import { computed, onMounted, reactive, ref } from 'vue'
import {
  NCard,
  NInput,
  NInputNumber,
  NSelect,
  NButton,
  NText,
  NSpin,
  NEmpty,
  NTag,
  NRadioGroup,
  NRadioButton,
  NSpace,
  NCheckbox,
  useMessage,
} from 'naive-ui'
import { open } from '@tauri-apps/plugin-dialog'
import { usePluginConfigStore } from '@/stores/pluginConfig'
import { getPluginAlignments, setPluginAlignment } from '@/api'
import type { SafeConfigItem, SafePluginInfo } from '@/api'

const store = usePluginConfigStore()
const message = useMessage()

/** v3 插件的输入权限标签（input_mask 位组合） */
function inputTags(plugin: SafePluginInfo): string[] {
  if (plugin.abi_version !== 3 || plugin.input_mask === 0) return []
  const tags: string[] = []
  if (plugin.input_mask & 1) tags.push('键盘钩子')
  if (plugin.input_mask & 2) tags.push('剪贴板')
  return tags
}

// v2 插件文字对齐已保存值：plugin_id → align（"left" | "center" | "right"）
const savedAlignments = ref<Record<string, string>>({})

// 对齐草稿：编辑后先存这里，点"保存"才提交
const alignDrafts = reactive<Record<string, string>>({})

async function loadAlignments() {
  try {
    savedAlignments.value = await getPluginAlignments()
    for (const k of Object.keys(alignDrafts)) delete alignDrafts[k]
  } catch (e) {
    message.error(`加载对齐配置失败：${e}`)
  }
}

function getAlignDraft(pluginId: string): string {
  if (alignDrafts[pluginId] !== undefined) return alignDrafts[pluginId]
  return savedAlignments.value[pluginId] ?? 'right'
}

function setAlignDraft(pluginId: string, v: string) {
  alignDrafts[pluginId] = v
}

function isAlignDirty(pluginId: string): boolean {
  const draft = getAlignDraft(pluginId)
  const saved = savedAlignments.value[pluginId] ?? 'right'
  return draft !== saved
}

// 本地草稿：所有配置项编辑后先存这里，点"保存"才统一提交
// key 格式：`${pluginId}$${configKey}`，未编辑时回退到 store.getValue
const drafts = reactive<Record<string, string>>({})

function draftKey(pluginId: string, key: string) {
  return `${pluginId}$${key}`
}

function getDraft(pluginId: string, item: SafeConfigItem): string {
  const k = draftKey(pluginId, item.key)
  if (drafts[k] !== undefined) return drafts[k]
  return store.getValue(pluginId, item.key)
}

function setDraft(pluginId: string, key: string, value: string) {
  drafts[draftKey(pluginId, key)] = value
}

function selectOptions(item: SafeConfigItem) {
  return item.options.map((o) => ({ label: o, value: o }))
}

// ==================== 目录选择器 ====================

async function pickDirectory(pluginId: string, key: string) {
  const selected = await open({ directory: true, multiple: false, title: '选择目录' })
  if (typeof selected === 'string') {
    setDraft(pluginId, key, selected)
  }
}

// ==================== 快捷键录入器 ====================

// 当前正在录入的配置项 key（`${pluginId}$${key}`），null 表示未在录入
const recordingKey = ref<string | null>(null)

function startRecording(pluginId: string, key: string) {
  recordingKey.value = draftKey(pluginId, key)
}

function stopRecording() {
  recordingKey.value = null
}

function isRecording(pluginId: string, key: string): boolean {
  return recordingKey.value === draftKey(pluginId, key)
}

/** 将 keydown 事件格式化为快捷键字符串 */
function formatHotkey(e: KeyboardEvent): string | null {
  const mods: string[] = []
  if (e.ctrlKey) mods.push('Ctrl')
  if (e.shiftKey) mods.push('Shift')
  if (e.altKey) mods.push('Alt')
  if (e.metaKey) mods.push('Win')

  // 必须至少有一个修饰键 + 一个普通键
  if (mods.length === 0) return null

  let keyName: string | null = null
  const key = e.key
  if (key.length === 1 && /[a-zA-Z]/.test(key)) {
    keyName = key.toUpperCase()
  } else if (key === 'ArrowUp') keyName = 'Up'
  else if (key === 'ArrowDown') keyName = 'Down'
  else if (key === 'ArrowLeft') keyName = 'Left'
  else if (key === 'ArrowRight') keyName = 'Right'
  else if (key === ' ') keyName = 'Space'
  else if (key === 'Enter') keyName = 'Enter'
  else if (key === 'Escape') keyName = 'Esc'
  else if (key === 'Tab') keyName = 'Tab'
  else if (/^F[1-9]$|^F1[0-2]$/.test(key)) keyName = key

  if (!keyName) return null
  // 不让浏览器快捷键（如 Ctrl+S）生效
  e.preventDefault()
  e.stopPropagation()
  return [...mods, keyName].join('+')
}

function onGlobalKeydown(e: KeyboardEvent) {
  if (!recordingKey.value) return
  // Escape 取消录入
  if (e.key === 'Escape') {
    stopRecording()
    e.preventDefault()
    return
  }
  const hotkey = formatHotkey(e)
  if (hotkey) {
    // recordingKey 格式为 `${pluginId}$${configKey}`
    const k = recordingKey.value
    const sep = k.indexOf('$')
    const pluginId = k.substring(0, sep)
    const key = k.substring(sep + 1)
    setDraft(pluginId, key, hotkey)
    stopRecording()
  }
}

// ==================== 撤销 ====================

function handleReset() {
  for (const k of Object.keys(drafts)) delete drafts[k]
  for (const k of Object.keys(alignDrafts)) delete alignDrafts[k]
  recordingKey.value = null
}

// ==================== dirty 统计 ====================

const dirtyCount = computed(() => {
  let count = 0
  for (const p of store.plugins) {
    if (p.abi_version === 2 && isAlignDirty(p.id)) count++
    for (const item of p.config_items) {
      if (store.isDirty(p.id, item.key, getDraft(p.id, item))) count++
    }
  }
  return count
})

const dirty = computed(() => dirtyCount.value > 0)

// ==================== 批量保存 ====================

async function saveAll() {
  const alignTasks: { pluginId: string; align: string }[] = []
  const cfgTasks: { pluginId: string; key: string; value: string }[] = []
  for (const p of store.plugins) {
    if (p.abi_version === 2 && isAlignDirty(p.id)) {
      alignTasks.push({ pluginId: p.id, align: getAlignDraft(p.id) })
    }
    for (const item of p.config_items) {
      const v = getDraft(p.id, item)
      if (store.isDirty(p.id, item.key, v)) {
        cfgTasks.push({ pluginId: p.id, key: item.key, value: v })
      }
    }
  }
  if (alignTasks.length === 0 && cfgTasks.length === 0) return

  const alignResults = await Promise.all(
    alignTasks.map((t) => setPluginAlignment(t.pluginId, t.align).then(() => true).catch(() => false)),
  )
  const cfgResults = await Promise.all(
    cfgTasks.map((t) => store.setValue(t.pluginId, t.key, t.value)),
  )

  const success = alignResults.filter((r) => r).length + cfgResults.filter((r) => r).length
  const fail = alignResults.length + cfgResults.length - success

  for (let i = 0; i < alignTasks.length; i++) {
    if (alignResults[i]) {
      savedAlignments.value[alignTasks[i].pluginId] = alignTasks[i].align
      delete alignDrafts[alignTasks[i].pluginId]
    }
  }

  if (fail === 0) {
    message.success(`已保存 ${success} 项`)
  } else if (success === 0) {
    message.error(`保存失败 ${fail} 项`)
  } else {
    message.warning(`保存 ${success} 项，失败 ${fail} 项`)
  }
}

onMounted(() => {
  store.load().catch((e) => {
    message.error(`加载失败：${e}`)
  })
  loadAlignments()
})
</script>

<template>
  <div class="flex flex-col h-full" @keydown="onGlobalKeydown" @keyup.esc="stopRecording">
    <!-- 顶部标题 + 操作区（与指标开关/窗口调整页一致） -->
    <div class="flex-between mb-4">
      <div>
        <h2 class="text-xl font-medium m-0">插件配置</h2>
        <p class="text-sm text-[var(--n-text-color-3)] mt-1 mb-0">
          配置 v2/v3 ABI 插件的自定义配置项
        </p>
      </div>
      <NSpace>
        <NButton :disabled="!dirty || store.saving" @click="handleReset">撤销</NButton>
        <NButton type="primary" :loading="store.saving" :disabled="!dirty" @click="saveAll">
          保存{{ dirtyCount > 0 ? ` (${dirtyCount})` : '' }}
        </NButton>
      </NSpace>
    </div>

    <!-- 内容区 -->
    <div class="flex-1 overflow-auto pr-1">
      <NSpin :show="store.loading">
        <NEmpty v-if="!store.loading && store.plugins.length === 0" description="暂无支持配置的插件" class="py-16" />
        <div v-else class="flex flex-col gap-4">
          <NCard v-for="p in store.plugins" :key="p.id" size="small" class="card-shadow">
            <template #header>
              <span class="text-base font-medium">{{ p.name }}</span>
              <NTag
                v-for="t in inputTags(p)"
                :key="t"
                size="small"
                :bordered="false"
                type="warning"
                round
                class="ml-2"
              >
                {{ t }}
              </NTag>
              <NTag size="small" :bordered="false" type="info" round class="ml-2">
                v{{ p.version }}
              </NTag>
            </template>
            <template #header-extra>
              <span class="text-xs text-[var(--n-text-color-3)]">
                {{ p.description }}
              </span>
            </template>

            <!-- 文字对齐：仅 v2 插件（v3 自绘，对齐由插件内部处理） -->
            <div v-if="p.abi_version === 2" class="cfg-row">
              <div class="cfg-head">
                <div class="cfg-label">
                  文字对齐
                  <span v-if="isAlignDirty(p.id)" class="dirty-dot" title="未保存" />
                </div>
                <div class="cfg-ctrl">
                  <NRadioGroup :value="getAlignDraft(p.id)" size="small" @update:value="(v: string) => setAlignDraft(p.id, v)">
                    <NRadioButton value="left">左对齐</NRadioButton>
                    <NRadioButton value="center">居中</NRadioButton>
                    <NRadioButton value="right">右对齐</NRadioButton>
                  </NRadioGroup>
                </div>
              </div>
              <NText depth="3" class="cfg-desc">
                单元格内文字的对齐方式（默认右对齐，超出 96px 自动隐藏）
              </NText>
            </div>

            <div v-for="item in p.config_items" :key="item.key" class="cfg-row">
              <div class="cfg-head">
                <div class="cfg-label">
                  {{ item.label }}
                  <span v-if="store.isDirty(p.id, item.key, getDraft(p.id, item))" class="dirty-dot" title="未保存" />
                </div>
                <div class="cfg-ctrl">
                  <!-- kind=0 文本 -->
                  <NInput
                    v-if="item.kind === 0"
                    :value="getDraft(p.id, item)"
                    size="small"
                    :placeholder="item.default_value"
                    :disabled="store.saving"
                    @update:value="(v: string) => setDraft(p.id, item.key, v)"
                  />
                  <!-- kind=1 数字 -->
                  <NInputNumber
                    v-else-if="item.kind === 1"
                    :value="Number(getDraft(p.id, item))"
                    size="small"
                    :disabled="store.saving"
                    @update:value="(v: number | null) => setDraft(p.id, item.key, String(v ?? item.default_value))"
                  />
                  <!-- kind=2 下拉 -->
                  <NSelect
                    v-else-if="item.kind === 2"
                    :value="getDraft(p.id, item)"
                    :options="selectOptions(item)"
                    size="small"
                    :disabled="store.saving"
                    @update:value="(v: string) => setDraft(p.id, item.key, v)"
                  />
                  <!-- kind=3 目录选择器 -->
                  <div v-else-if="item.kind === 3" class="dir-picker">
                    <NInput
                      :value="getDraft(p.id, item)"
                      size="small"
                      :placeholder="item.default_value || '点击右侧按钮选择目录'"
                      :disabled="store.saving"
                      readonly
                      class="dir-input"
                      @update:value="(v: string) => setDraft(p.id, item.key, v)"
                    />
                    <NButton size="small" :disabled="store.saving" @click="pickDirectory(p.id, item.key)">
                      <span class="i-ion-folder-open-outline text-base align-middle" />
                    </NButton>
                  </div>
                  <!-- kind=4 快捷键录入器 -->
                  <div v-else-if="item.kind === 4" class="hotkey-recorder">
                    <NInput
                      :value="isRecording(p.id, item.key) ? '按下快捷键…' : getDraft(p.id, item)"
                      size="small"
                      :disabled="store.saving"
                      readonly
                      :class="{ recording: isRecording(p.id, item.key) }"
                      @click="startRecording(p.id, item.key)"
                    />
                    <NButton
                      v-if="isRecording(p.id, item.key)"
                      size="small"
                      @click="stopRecording"
                    >
                      取消
                    </NButton>
                  </div>
                  <!-- kind=5 复选框 -->
                  <NCheckbox
                    v-else-if="item.kind === 5"
                    :checked="getDraft(p.id, item) === '1'"
                    :disabled="store.saving"
                    @update:checked="(v: boolean) => setDraft(p.id, item.key, v ? '1' : '0')"
                  />
                </div>
              </div>
              <NText depth="3" class="cfg-desc">
                {{ item.description }}
              </NText>
            </div>

            <!-- 该插件没有配置项时的兜底 -->
            <NText v-if="p.config_items.length === 0" depth="3" class="text-xs">
              此插件未声明任何配置项
            </NText>
          </NCard>
        </div>
      </NSpin>
    </div>
  </div>
</template>

<style scoped>
.cfg-row {
  display: flex;
  flex-direction: column;
  padding: 8px 12px;
  border-radius: 6px;
  transition: background-color 0.2s;
}

.cfg-row+.cfg-row {
  margin-top: 2px;
}

.cfg-row:hover {
  background-color: var(--n-color-hover);
}

.cfg-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
}

.cfg-label {
  font-size: 13px;
  font-weight: 500;
  display: flex;
  align-items: center;
  gap: 6px;
}

.cfg-ctrl {
  flex-shrink: 0;
  width: 280px;
  display: flex;
  justify-content: flex-end;
  align-items: center;
  gap: 4px;
}

.cfg-desc {
  font-size: 11px;
  margin-top: 4px;
  line-height: 1.5;
}

.dirty-dot {
  display: inline-block;
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background-color: var(--n-color-warning, #f0a020);
}

.dir-picker {
  display: flex;
  width: 100%;
  gap: 4px;
}

.dir-picker .dir-input {
  flex: 1;
  cursor: pointer;
}

.hotkey-recorder {
  display: flex;
  width: 100%;
  gap: 4px;
}

.hotkey-recorder .n-input {
  flex: 1;
  cursor: pointer;
}

.hotkey-recorder .n-input.recording :deep(.n-input__input-el) {
  color: var(--n-color-warning, #f0a020);
}
</style>
