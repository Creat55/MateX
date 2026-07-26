<script setup lang="ts">
import { onMounted, computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import {
  NCard,
  NCheckbox,
  NButton,
  NSpace,
  NSpin,
  NEmpty,
  NTag,
  NAlert,
  useMessage,
} from 'naive-ui'
import { listen } from '@tauri-apps/api/event'
import { useMetricStore } from '@/stores/metric'
import type { SafePluginInfo } from '@/api'

const { t } = useI18n()
const store = useMetricStore()
const message = useMessage()
const loadErrors = ref<string[]>([])

const dirty = computed(() => store.isDirty())

/** v3 插件的输入权限标签（input_mask 位组合） */
function inputTags(plugin: SafePluginInfo): string[] {
  if (plugin.abi_version !== 3 || plugin.input_mask === 0) return []
  const tags: string[] = []
  if (plugin.input_mask & 1) tags.push(t('tags.keyboard_hook'))
  if (plugin.input_mask & 2) tags.push(t('tags.clipboard'))
  return tags
}

/** 排序区只显示已勾选的 metric */
const orderedEnabledKeys = computed(() => store.orderPending)

onMounted(() => {
  store.load().catch((e) => {
    message.error(t('toast.plugin_load_failed', [e]))
  })
  // 监听后端插件加载错误（dll 找到了但加载失败，如依赖缺失）
  listen<string[]>('plugin-load-error', (event) => {
    if (event.payload && event.payload.length > 0) {
      loadErrors.value = event.payload
    }
  })
})

function handleToggle(pluginId: string, metricId: string, value: boolean) {
  store.toggle(pluginId, metricId, value)
}

async function handleSave() {
  try {
    await store.save()
    message.success(t('toast.saved'))
  } catch (e) {
    message.error(t('toast.save_failed', [e]))
  }
}

function handleReset() {
  store.reset()
  message.info(t('toast.undone'))
}

function handleMoveUp(key: string) {
  store.moveUp(key)
}

function handleMoveDown(key: string) {
  store.moveDown(key)
}
</script>

<template>
  <div class="flex flex-col h-full">
    <!-- 顶部标题 + 操作区 -->
    <div class="flex-between mb-4">
      <div>
        <h2 class="text-xl font-medium m-0">{{ t('metrics.title') }}</h2>
        <p class="text-sm text-[var(--n-text-color-3)] mt-1 mb-0">
          {{ t('metrics.subtitle') }}
        </p>
      </div>
      <NSpace>
        <NButton
          :disabled="!dirty || store.saving"
          @click="handleReset"
        >
          {{ t('common.undo') }}
        </NButton>
        <NButton
          type="primary"
          :loading="store.saving"
          :disabled="!dirty"
          @click="handleSave"
        >
          {{ t('common.save') }}
        </NButton>
      </NSpace>
    </div>

    <!-- 内容区 -->
    <div class="flex-1 overflow-auto pr-1">
      <NSpin :show="store.loading">
        <!-- dll 加载失败错误提示 -->
        <NAlert
          v-if="loadErrors.length > 0"
          type="error"
          class="mb-4"
          :title="t('metrics.partial_failed')"
        >
          <div v-for="(err, i) in loadErrors" :key="i" class="text-sm">{{ err }}</div>
        </NAlert>

        <NEmpty
          v-if="!store.loading && store.plugins.length === 0"
          :description="t('metrics.no_plugins')"
          class="py-20"
        />

        <div v-else class="grid grid-cols-1 lg:grid-cols-2 gap-4">
          <NCard
            v-for="plugin in store.plugins"
            :key="plugin.id"
            :title="plugin.name"
            size="small"
            class="card-shadow"
          >
            <template #header-extra>
              <NSpace size="small" align="center">
                <NTag
                  v-for="tag in inputTags(plugin)"
                  :key="tag"
                  size="small"
                  :bordered="false"
                  type="warning"
                >
                  {{ tag }}
                </NTag>
                <NTag size="small" :bordered="false" type="info">
                  v{{ plugin.version }}
                </NTag>
                <span class="text-xs text-[var(--n-text-color-3)]">
                  {{ t('metrics.by_author', [plugin.author]) }}
                </span>
              </NSpace>
            </template>

            <p
              v-if="plugin.description"
              class="text-sm text-[var(--n-text-color-2)] mt-0 mb-3"
            >
              {{ plugin.description }}
            </p>

            <div class="flex flex-col gap-2">
              <div
                v-for="metric in plugin.metrics"
                :key="metric.id"
                class="flex-between py-1.5 px-2 rounded hover:bg-[var(--n-color-hover)] transition-colors"
              >
                <div class="flex flex-col">
                  <span class="text-sm font-medium">{{ metric.name }}</span>
                  <span
                    v-if="metric.description"
                    class="text-xs text-[var(--n-text-color-3)] mt-0.5"
                  >
                    {{ metric.description }}
                  </span>
                </div>
                <NCheckbox
                  :checked="store.getEnabled(plugin.id, metric.id)"
                  @update:checked="(v) => handleToggle(plugin.id, metric.id, v)"
                />
              </div>
            </div>
          </NCard>
        </div>

        <!-- 显示顺序排序区 -->
        <NCard
          v-if="!store.loading && store.plugins.length > 0"
          :title="t('metrics.display_order')"
          size="small"
          class="card-shadow mt-4"
        >
          <p class="text-sm text-[var(--n-text-color-3)] mt-0 mb-3">
            {{ t('metrics.order_desc') }}
          </p>
          <NEmpty
            v-if="orderedEnabledKeys.length === 0"
            :description="t('metrics.no_selection')"
            size="small"
            class="py-8"
          />
          <div v-else class="flex flex-col gap-1">
            <div
              v-for="(key, idx) in orderedEnabledKeys"
              :key="key"
              class="flex items-center gap-3 py-1.5 px-3 rounded hover:bg-[var(--n-color-hover)] transition-colors"
            >
              <span class="text-xs text-[var(--n-text-color-3)] w-6 text-right">
                {{ idx + 1 }}
              </span>
              <span class="text-sm flex-1 truncate">
                {{ store.keyToLabel(key) }}
              </span>
              <NSpace size="small">
                <NButton
                  size="tiny"
                  quaternary
                  :disabled="idx === 0"
                  @click="handleMoveUp(key)"
                >
                  ↑
                </NButton>
                <NButton
                  size="tiny"
                  quaternary
                  :disabled="idx === orderedEnabledKeys.length - 1"
                  @click="handleMoveDown(key)"
                >
                  ↓
                </NButton>
              </NSpace>
            </div>
          </div>
        </NCard>
      </NSpin>
    </div>
  </div>
</template>
