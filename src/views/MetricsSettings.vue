<script setup lang="ts">
import { onMounted, computed, ref } from 'vue'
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

const store = useMetricStore()
const message = useMessage()
const loadErrors = ref<string[]>([])

const dirty = computed(() => store.isDirty())

onMounted(() => {
  store.load().catch((e) => {
    message.error(`加载插件失败：${e}`)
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
    message.success('已保存')
  } catch (e) {
    message.error(`保存失败：${e}`)
  }
}

function handleReset() {
  store.reset()
  message.info('已撤销修改')
}
</script>

<template>
  <div class="flex flex-col h-full">
    <!-- 顶部标题 + 操作区 -->
    <div class="flex-between mb-4">
      <div>
        <h2 class="text-xl font-medium m-0">指标开关</h2>
        <p class="text-sm text-[var(--n-text-color-3)] mt-1 mb-0">
          勾选要显示在任务栏上的监控指标
        </p>
      </div>
      <NSpace>
        <NButton
          :disabled="!dirty || store.saving"
          @click="handleReset"
        >
          撤销
        </NButton>
        <NButton
          type="primary"
          :loading="store.saving"
          :disabled="!dirty"
          @click="handleSave"
        >
          保存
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
          title="部分插件加载失败"
        >
          <div v-for="(err, i) in loadErrors" :key="i" class="text-sm">{{ err }}</div>
        </NAlert>

        <NEmpty
          v-if="!store.loading && store.plugins.length === 0"
          description="未发现任何插件"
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
                <NTag size="small" :bordered="false" type="info">
                  v{{ plugin.version }}
                </NTag>
                <span class="text-xs text-[var(--n-text-color-3)]">
                  by {{ plugin.author }}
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
      </NSpin>
    </div>
  </div>
</template>
