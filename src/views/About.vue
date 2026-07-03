<script setup lang="ts">
import { onMounted, ref } from 'vue'
import {
  NCard,
  NSwitch,
  NSpin,
  NButton,
  NSpace,
  NTag,
  useMessage,
} from 'naive-ui'
import {
  getAppInfo,
  getAutostartEnabled,
  setAutostartEnabled,
  openConfigDir,
  type AppInfo,
} from '@/api'

const message = useMessage()
const info = ref<AppInfo | null>(null)
const loading = ref(false)
const autostart = ref(false)
const autostartSaving = ref(false)
const openingDir = ref(false)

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

async function handleOpenConfigDir() {
  openingDir.value = true
  try {
    await openConfigDir()
    message.success('已打开配置目录')
  } catch (e) {
    message.error(`打开失败：${e}`)
  } finally {
    openingDir.value = false
  }
}
</script>

<template>
  <div class="flex flex-col h-full">
    <!-- 顶部标题区（与其它页保持一致） -->
    <div class="flex-between mb-4">
      <div>
        <h2 class="text-xl font-medium m-0">关于</h2>
        <p class="text-sm text-[var(--n-text-color-3)] mt-1 mb-0">
          应用信息与偏好设置
        </p>
      </div>
    </div>

    <!-- 内容区 -->
    <div class="flex-1 overflow-auto pr-1">
      <NSpin :show="loading">
        <div class="max-w-2xl flex flex-col gap-4">
          <!-- ==================== 应用信息 ==================== -->
          <NCard size="small" class="card-shadow" :content-style="{ padding: '24px' }">
            <div class="hero">
              <img src="/icon.png" alt="MateX" class="hero-logo" />
              <div class="hero-text">
                <div class="hero-title">
                  <span class="hero-name">{{ info?.name ?? 'MateX' }}</span>
                  <NTag size="small" :bordered="false" type="info" round>
                    v{{ info?.version ?? '...' }}
                  </NTag>
                </div>
                <p class="hero-desc">
                  {{ info?.description ?? '轻巧的任务栏系统监控' }}
                </p>
                <div v-if="info?.authors" class="hero-author">
                  作者 · {{ info.authors }}
                </div>
              </div>
            </div>
          </NCard>

          <!-- ==================== 偏好设置 ==================== -->
          <NCard title="偏好设置" size="small" class="card-shadow">
            <div class="setting-row">
              <div class="setting-info">
                <div class="setting-title">开机自动启动</div>
                <div class="setting-desc">登录系统时自动启动 MateX</div>
              </div>
              <NSwitch
                :value="autostart"
                :loading="autostartSaving"
                :disabled="loading"
                @update:value="handleAutostartChange"
              />
            </div>
          </NCard>

          <!-- ==================== 配置文件 ==================== -->
          <NCard title="配置文件" size="small" class="card-shadow">
            <div class="setting-row">
              <div class="setting-info">
                <div class="setting-title">用户配置目录</div>
                <div class="setting-desc">
                  打开资源管理器并定位到 settings.json 所在目录，可手动备份或编辑配置
                </div>
              </div>
              <NButton
                type="primary"
                ghost
                :loading="openingDir"
                @click="handleOpenConfigDir"
              >
                打开目录
              </NButton>
            </div>
          </NCard>

          <!-- ==================== 页脚 ==================== -->
          <div class="footer-text">
            <NSpace align="center" justify="center" size="small">
              <span>使用 Tauri · Rust · Vue 构建</span>
            </NSpace>
          </div>
        </div>
      </NSpin>
    </div>
  </div>
</template>

<style scoped>
.hero {
  display: flex;
  align-items: center;
  gap: 20px;
}
.hero-logo {
  width: 72px;
  height: 72px;
  flex-shrink: 0;
  border-radius: 14px;
  object-fit: contain;
  /* 微妙的阴影让 logo 在浅色/深色背景下都突出 */
  box-shadow: 0 4px 12px rgba(0, 0, 0, 0.08);
}
.hero-text {
  flex: 1;
  min-width: 0;
}
.hero-title {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
}
.hero-name {
  font-size: 20px;
  font-weight: 600;
  letter-spacing: 0.2px;
}
.hero-desc {
  margin: 6px 0 0 0;
  font-size: 13px;
  color: var(--n-text-color-3);
  line-height: 1.5;
}
.hero-author {
  margin-top: 4px;
  font-size: 12px;
  color: var(--n-text-color-3);
  opacity: 0.8;
}

.setting-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  padding: 4px 0;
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

.footer-text {
  text-align: center;
  font-size: 12px;
  color: var(--n-text-color-3);
  opacity: 0.7;
  padding: 8px 0 4px;
}
</style>
