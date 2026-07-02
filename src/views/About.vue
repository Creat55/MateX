<script setup lang="ts">
import { onMounted, ref } from 'vue'
import {
  NCard,
  NCheckbox,
  NSpin,
  NDescriptions,
  NDescriptionsItem,
  NTag,
  useMessage,
} from 'naive-ui'
import { getAppInfo, getAutostartEnabled, setAutostartEnabled, type AppInfo } from '@/api'

const message = useMessage()
const info = ref<AppInfo | null>(null)
const loading = ref(false)
const autostart = ref(false)
const autostartSaving = ref(false)

onMounted(async () => {
  loading.value = true
  try {
    const [appInfo, enabled] = await Promise.all([getAppInfo(), getAutostartEnabled()])
    info.value = appInfo
    autostart.value = enabled
  } catch (e) {
    message.error(`加载失败：${e}`)
  } finally {
    loading.value = false
  }
})

async function handleAutostartChange(v: boolean) {
  autostartSaving.value = true
  try {
    await setAutostartEnabled(v)
    autostart.value = v
    message.success(v ? '已启用开机自启' : '已关闭开机自启')
  } catch (e) {
    autostart.value = !v
    message.error(`设置失败：${e}`)
  } finally {
    autostartSaving.value = false
  }
}
</script>

<template>
  <div class="flex flex-col h-full">
    <!-- 顶部标题 + 操作区（与其它页一致） -->
    <div class="flex-between mb-4">
      <div>
        <h2 class="text-xl font-medium m-0">关于</h2>
        <p class="text-sm text-[var(--n-text-color-3)] mt-1 mb-0">应用信息与启动设置</p>
      </div>
    </div>

    <!-- 内容区 -->
    <div class="flex-1 overflow-auto pr-1">
      <NSpin :show="loading">
        <div class="max-w-2xl flex flex-col gap-4">
          <!-- ==================== 应用信息 ==================== -->
          <NCard size="small" class="card-shadow">
            <div class="hero">
              <div class="hero-logo">📊</div>
              <div class="hero-text">
                <div class="hero-title">
                  <span class="text-lg font-semibold">{{ info?.name ?? 'MateX' }}</span>
                  <NTag size="small" :bordered="false" type="info" round>
                    v{{ info?.version ?? '...' }}
                  </NTag>
                </div>
                <p class="hero-desc">{{ info?.description ?? '任务栏系统监控' }}</p>
              </div>
            </div>

            <NDescriptions label-placement="left" :column="1" bordered size="small" class="mt-4">
              <NDescriptionsItem label="版本">
                v{{ info?.version ?? '-' }}
              </NDescriptionsItem>
              <NDescriptionsItem label="作者">
                {{ info?.authors ?? '-' }}
              </NDescriptionsItem>
              <NDescriptionsItem label="标识符">
                <code class="identifier">{{ info?.identifier ?? '-' }}</code>
              </NDescriptionsItem>
            </NDescriptions>
          </NCard>

          <!-- ==================== 启动设置 ==================== -->
          <NCard title="启动设置" size="small" class="card-shadow">
            <div class="autostart-row">
              <div class="autostart-info">
                <div class="autostart-title">开机自动启动</div>
                <div class="autostart-desc">登录系统时自动启动 MateX</div>
              </div>
              <NCheckbox
                :checked="autostart"
                :disabled="autostartSaving || loading"
                size="large"
                @update:checked="handleAutostartChange"
              >
                {{ autostart ? '已启用' : '已关闭' }}
              </NCheckbox>
            </div>
          </NCard>

          <!-- ==================== 技术栈 ==================== -->
          <NCard title="技术栈" size="small" class="card-shadow">
            <div class="flex flex-wrap gap-2">
              <NTag size="small" :bordered="false" type="primary">Tauri 2</NTag>
              <NTag size="small" :bordered="false" type="info">Rust</NTag>
              <NTag size="small" :bordered="false" type="success">Vue 3</NTag>
              <NTag size="small" :bordered="false" type="warning">naive-ui</NTag>
              <NTag size="small" :bordered="false">Win32</NTag>
              <NTag size="small" :bordered="false">GDI</NTag>
              <NTag size="small" :bordered="false">UIA</NTag>
            </div>
          </NCard>
        </div>
      </NSpin>
    </div>
  </div>
</template>

<style scoped>
.hero {
  display: flex;
  align-items: center;
  gap: 16px;
}
.hero-logo {
  font-size: 40px;
  line-height: 1;
  flex-shrink: 0;
}
.hero-title {
  display: flex;
  align-items: center;
  gap: 10px;
}
.hero-desc {
  margin: 4px 0 0 0;
  font-size: 13px;
  color: var(--n-text-color-3);
}
.identifier {
  font-size: 11px;
  background: var(--n-color-hover);
  padding: 2px 6px;
  border-radius: 3px;
  font-family: 'Consolas', 'Courier New', monospace;
}
.autostart-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  padding: 4px 0;
}
.autostart-info {
  flex: 1;
}
.autostart-title {
  font-size: 14px;
  font-weight: 500;
}
.autostart-desc {
  font-size: 12px;
  color: var(--n-text-color-3);
  margin-top: 4px;
}
</style>
