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
  useMessage,
} from 'naive-ui'
import { usePluginConfigStore } from '@/stores/pluginConfig'
import { getPluginAlignments, setPluginAlignment } from '@/api'
import type { ConfigItemView } from '@/api'

const store = usePluginConfigStore()
const message = useMessage()

// v2 插件文字对齐已保存值：plugin_id → align_left（true=左对齐, false=右对齐）
const savedAlignments = ref<Record<string, boolean>>({})

// 对齐草稿：编辑后先存这里，点"保存"才提交
const alignDrafts = reactive<Record<string, boolean>>({})

async function loadAlignments() {
  try {
    savedAlignments.value = await getPluginAlignments()
    // 清空草稿，回退到已保存值
    for (const k of Object.keys(alignDrafts)) delete alignDrafts[k]
  } catch (e) {
    message.error(`加载对齐配置失败：${e}`)
  }
}

function getAlignDraft(pluginId: string): boolean {
  if (alignDrafts[pluginId] !== undefined) return alignDrafts[pluginId]
  return savedAlignments.value[pluginId] ?? false
}

function setAlignDraft(pluginId: string, v: boolean) {
  alignDrafts[pluginId] = v
}

function isAlignDirty(pluginId: string): boolean {
  const draft = getAlignDraft(pluginId)
  const saved = savedAlignments.value[pluginId] ?? false
  return draft !== saved
}

// 本地草稿：所有配置项编辑后先存这里，点"保存"才统一提交
// key 格式：`${pluginId}$${configKey}`，未编辑时回退到 store.getValue
const drafts = reactive<Record<string, string>>({})

function draftKey(pluginId: string, key: string) {
  return `${pluginId}$${key}`
}

function getDraft(pluginId: string, item: ConfigItemView): string {
  const k = draftKey(pluginId, item.key)
  if (drafts[k] !== undefined) return drafts[k]
  return store.getValue(pluginId, item.key)
}

function setDraft(pluginId: string, key: string, value: string) {
  drafts[draftKey(pluginId, key)] = value
}

function selectOptions(item: ConfigItemView) {
  return item.options.map((o) => ({ label: o, value: o }))
}

// 统计有修改的项数量（对齐 + 配置项，用于保存按钮文案 + disabled）
const dirtyCount = computed(() => {
  let count = 0
  for (const p of store.plugins) {
    if (isAlignDirty(p.id)) count++
    for (const item of p.config_items) {
      if (store.isDirty(p.id, item.key, getDraft(p.id, item))) count++
    }
  }
  return count
})

// 批量保存：对齐走 setPluginAlignment，配置项走 store.setValue（两条后端路径）
async function saveAll() {
  // 1. 收集对齐改动
  const alignTasks: { pluginId: string; alignLeft: boolean }[] = []
  // 2. 收集配置项改动
  const cfgTasks: { pluginId: string; key: string; value: string }[] = []
  for (const p of store.plugins) {
    if (isAlignDirty(p.id)) {
      alignTasks.push({ pluginId: p.id, alignLeft: getAlignDraft(p.id) })
    }
    for (const item of p.config_items) {
      const v = getDraft(p.id, item)
      if (store.isDirty(p.id, item.key, v)) {
        cfgTasks.push({ pluginId: p.id, key: item.key, value: v })
      }
    }
  }
  if (alignTasks.length === 0 && cfgTasks.length === 0) return

  // 并行提交两类改动
  const alignResults = await Promise.all(
    alignTasks.map((t) => setPluginAlignment(t.pluginId, t.alignLeft).then(() => true).catch(() => false)),
  )
  const cfgResults = await Promise.all(
    cfgTasks.map((t) => store.setValue(t.pluginId, t.key, t.value)),
  )

  const success = alignResults.filter((r) => r).length + cfgResults.filter((r) => r).length
  const fail = alignResults.length + cfgResults.length - success

  // 成功的对齐回写到 savedAlignments，让 isDirty 归零
  for (let i = 0; i < alignTasks.length; i++) {
    if (alignResults[i]) {
      savedAlignments.value[alignTasks[i].pluginId] = alignTasks[i].alignLeft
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

function handleRefresh() {
  for (const k of Object.keys(drafts)) delete drafts[k]
  store.load().catch((e) => {
    message.error(`加载失败：${e}`)
  })
  loadAlignments()
}

onMounted(() => {
  store.load().catch((e) => {
    message.error(`加载失败：${e}`)
  })
  loadAlignments()
})
</script>

<template>
  <div class="flex flex-col h-full">
    <!-- 顶部标题 + 刷新按钮 -->
    <div class="flex-between mb-4">
      <div>
        <h2 class="text-xl font-medium m-0">插件配置</h2>
        <p class="text-sm text-[var(--n-text-color-3)] mt-1 mb-0">
          配置 v2 ABI 插件的自定义配置项
        </p>
      </div>
      <NButton :loading="store.loading" @click="handleRefresh">
        <span class="i-ion-refresh-outline text-base mr-1 align-middle" />
        <span class="align-middle">刷新</span>
      </NButton>
    </div>

    <!-- 内容区 -->
    <div class="flex-1 overflow-auto pr-1">
      <NSpin :show="store.loading">
        <NEmpty v-if="!store.loading && store.plugins.length === 0" description="暂无支持配置的插件" class="py-16" />
        <div v-else class="flex flex-col gap-4">
          <NCard v-for="p in store.plugins" :key="p.id" size="small" class="card-shadow">
            <template #header>
              <span class="text-base font-medium">{{ p.name }}</span>
              <NTag size="small" :bordered="false" type="info" round class="ml-2">
                v{{ p.version }}
              </NTag>
            </template>
            <template #header-extra>
              <span class="text-xs text-[var(--n-text-color-3)]">
                {{ p.description }}
              </span>
            </template>

            <!-- 文字对齐（强制显示在每个 v2 插件卡片中，与 config_items 同样式） -->
            <div class="cfg-row">
              <div class="cfg-head">
                <div class="cfg-label">
                  文字对齐
                  <span v-if="isAlignDirty(p.id)" class="dirty-dot" title="未保存" />
                </div>
                <div class="cfg-ctrl">
                  <NRadioGroup :value="getAlignDraft(p.id)" size="small" @update:value="(v: boolean) => setAlignDraft(p.id, v)">
                    <NRadioButton :value="false">右对齐</NRadioButton>
                    <NRadioButton :value="true">左对齐</NRadioButton>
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
                  <NInput v-if="item.kind === 0" :value="getDraft(p.id, item)" size="small" :placeholder="item.default_value" :disabled="store.saving" @update:value="(v: string) => setDraft(p.id, item.key, v)" />
                  <!-- kind=1 数字 -->
                  <NInputNumber v-else-if="item.kind === 1" :value="Number(getDraft(p.id, item))" size="small" :disabled="store.saving" @update:value="(v: number | null) => setDraft(p.id, item.key, String(v ?? item.default_value))" />
                  <!-- kind=2 下拉 -->
                  <NSelect v-else-if="item.kind === 2" :value="getDraft(p.id, item)" :options="selectOptions(item)" size="small" :disabled="store.saving" @update:value="(v: string) => setDraft(p.id, item.key, v)" />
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

          <!-- 底部保存按钮 -->
          <div class="flex justify-end pt-2 pb-4">
            <NButton type="primary" :disabled="dirtyCount === 0 || store.saving" :loading="store.saving" @click="saveAll">
              保存{{ dirtyCount > 0 ? ` (${dirtyCount})` : '' }}
            </NButton>
          </div>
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
  width: 240px;
  display: flex;
  justify-content: flex-end;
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
</style>
