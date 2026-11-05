<script setup lang="ts">
import { onMounted, ref, computed } from 'vue'
import { useI18n } from 'vue-i18n'
import {
  NCard,
  NSwitch,
  NSpin,
  NButton,
  NSpace,
  NTag,
  NSelect,
  NModal,
  NScrollbar,
  useMessage,
} from 'naive-ui'
import {
  getAppInfo,
  getAutostartEnabled,
  setAutostartEnabled,
  openConfigDir,
  getLanguage,
  getLocaleOptions,
  type AppInfo,
  type LocaleOptions,
} from '@/api'
import { localeNativeName, changeLanguage } from '@/i18n'
// 应用图标直接复用打包图标源文件，避免在 public/ 里维护一份不同步的副本
import appIcon from '../../src-tauri/icons/icon.png'

const { t } = useI18n()
const message = useMessage()
const info = ref<AppInfo | null>(null)
const loading = ref(false)
const autostart = ref(false)
const autostartSaving = ref(false)
const openingDir = ref(false)

// 语言选择器
const localeOptions = ref<LocaleOptions | null>(null)
const currentLanguage = ref('')
const languageSaving = ref(false)

/** 语言下拉选项：直接列出后端动态返回的可用语言 */
const languageSelectOptions = computed(() => {
  const locales = localeOptions.value?.locales ?? []
  return locales.map(loc => ({ label: localeNativeName(loc), value: loc }))
})

onMounted(async () => {
  loading.value = true
  try {
    const [appInfo, enabled, lang, opts] = await Promise.all([
      getAppInfo(),
      getAutostartEnabled(),
      getLanguage(),
      getLocaleOptions(),
    ])
    info.value = appInfo
    autostart.value = enabled
    localeOptions.value = opts
    currentLanguage.value = lang
  } catch (e) {
    message.error(t('toast.load_failed', [e]))
  } finally {
    loading.value = false
  }
})

async function handleAutostartChange(v: boolean) {
  autostartSaving.value = true
  try {
    await setAutostartEnabled(v)
    autostart.value = v
    message.success(v ? t('toast.autostart_enabled') : t('toast.autostart_disabled'))
  } catch (e) {
    autostart.value = !v
    message.error(t('toast.set_failed', [e]))
  } finally {
    autostartSaving.value = false
  }
}

async function handleOpenConfigDir() {
  openingDir.value = true
  try {
    await openConfigDir()
    message.success(t('toast.config_dir_opened'))
  } catch (e) {
    message.error(t('toast.open_failed', [e]))
  } finally {
    openingDir.value = false
  }
}

async function handleLanguageChange(v: string) {
  languageSaving.value = true
  const prev = currentLanguage.value
  try {
    await changeLanguage(v)
    currentLanguage.value = v
    message.success(t('toast.language_changed'))
  } catch (e) {
    currentLanguage.value = prev
    message.error(t('toast.set_failed', [e]))
  } finally {
    languageSaving.value = false
  }
}

// ============================================================
//  开源许可数据
//  依赖列表在构建时确定，不会动态变化，直接硬编码。
//  MPL-2.0 组件需单独展示（弱 copyleft，法律要求保留 license 声明）。
//  宽松许可组件合并展示以减少视觉噪音。
// ============================================================
const showLicenses = ref(false)

/** MPL-2.0 组件（弱 copyleft，需重点声明） */
const mplComponents = [
  { name: 'symphonia', version: '0.5.5', desc: 'Rust audio decoding library' },
  { name: 'LibreHardwareMonitorLib', version: '0.9.0', desc: '.NET hardware monitoring library' },
]

/** 宽松许可组件（MIT / Apache-2.0 / ISC / BSD / 0BSD） */
const permissiveComponents = [
  'Tauri 2', 'Vue 3', 'Naive UI', 'Pinia', 'Vue Router', 'Vue I18n',
  'serde', 'serde_json', 'indexmap', 'thiserror', 'windows-rs',
  'libloading', 'sys-locale', 'sysinfo', 'wmi', 'cpal',
  'rustfft', 'rand', 'base64', 'charset', 'quoted_printable',
  'chrono', 'urlencoding', 'native-tls', 'HidSharp',
  '@iconify-json/ion', 'Vite', 'TypeScript',
  'UnoCSS', 'vue-tsc',
]
</script>

<template>
  <div class="flex flex-col h-full">
    <!-- 顶部标题区（与其它页保持一致） -->
    <div class="flex-between mb-4">
      <div>
        <h2 class="text-xl font-medium m-0">{{ t('about.title') }}</h2>
        <p class="text-sm text-[var(--n-text-color-3)] mt-1 mb-0">
          {{ t('about.subtitle') }}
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
              <img :src="appIcon" alt="Mate∞" class="hero-logo" />
              <div class="hero-text">
                <div class="hero-title">
                  <span class="hero-name">{{ info?.name ?? 'Mate∞' }}</span>
                  <NTag size="small" :bordered="false" type="info" round>
                    v{{ info?.version ?? '...' }}
                  </NTag>
                </div>
                <p class="hero-desc">
                  {{ info?.description ?? t('about.description') }}
                </p>
                <div v-if="info?.authors" class="hero-author">
                  {{ t('about.author') }} · {{ info.authors }}
                </div>
              </div>
            </div>
          </NCard>

          <!-- ==================== 偏好设置 ==================== -->
          <NCard :title="t('about.preferences')" size="small" class="card-shadow">
            <div class="setting-row">
              <div class="setting-info">
                <div class="setting-title">{{ t('about.autostart_title') }}</div>
                <div class="setting-desc">{{ t('about.autostart_desc') }}</div>
              </div>
              <NSwitch :value="autostart" :loading="autostartSaving" :disabled="loading" @update:value="handleAutostartChange" />
            </div>
            <div class="setting-row">
              <div class="setting-info">
                <div class="setting-title">{{ t('about.language_title') }}</div>
                <div class="setting-desc">{{ t('about.language_desc') }}</div>
              </div>
              <NSelect
                :value="currentLanguage"
                :options="languageSelectOptions"
                :loading="languageSaving"
                :disabled="loading"
                size="small"
                class="lang-select"
                @update:value="handleLanguageChange"
              />
            </div>
          </NCard>

          <!-- ==================== 配置文件 ==================== -->
          <NCard :title="t('about.config_file')" size="small" class="card-shadow">
            <div class="setting-row">
              <div class="setting-info">
                <div class="setting-title">{{ t('about.config_dir_title') }}</div>
                <div class="setting-desc">{{ t('about.config_dir_desc') }}</div>
              </div>
              <NButton type="primary" ghost :loading="openingDir" @click="handleOpenConfigDir">
                {{ t('about.open_dir') }}
              </NButton>
            </div>
          </NCard>

          <!-- ==================== 开源许可 ==================== -->
          <NCard :title="t('about.licenses_title')" size="small" class="card-shadow">
            <div class="setting-row">
              <div class="setting-info">
                <div class="setting-title">{{ t('about.licenses_title') }}</div>
                <div class="setting-desc">{{ t('about.licenses_desc') }}</div>
              </div>
              <NButton quaternary size="small" @click="showLicenses = true">
                {{ t('about.licenses_view') }}
              </NButton>
            </div>
          </NCard>

          <!-- ==================== 页脚 ==================== -->
          <div class="footer-text">
            <NSpace align="center" justify="center" size="small">
              <span>{{ t('about.footer') }}</span>
            </NSpace>
          </div>
        </div>
      </NSpin>
    </div>

    <!-- ==================== 开源许可弹窗 ==================== -->
    <NModal
      v-model:show="showLicenses"
      preset="card"
      :title="t('about.licenses_modal_title')"
      class="licenses-modal"
      :bordered="false"
      size="huge"
    >
      <NScrollbar style="max-height: 60vh">
        <div class="licenses-content">
          <!-- MPL-2.0 组件 -->
          <div class="license-section">
            <div class="license-section-title">{{ t('about.licenses_mpl_section') }}</div>
            <p class="license-note">{{ t('about.licenses_mpl_note') }}</p>
            <div class="license-list">
              <div v-for="comp in mplComponents" :key="comp.name" class="license-item">
                <span class="license-name">{{ comp.name }}</span>
                <NTag size="tiny" :bordered="false" type="warning" round>v{{ comp.version }}</NTag>
                <span class="license-desc">{{ comp.desc }}</span>
              </div>
            </div>
          </div>

          <!-- 宽松许可组件 -->
          <div class="license-section">
            <div class="license-section-title">{{ t('about.licenses_permissive_section') }}</div>
            <div class="license-tags">
              <NTag
                v-for="comp in permissiveComponents"
                :key="comp"
                size="small"
                :bordered="false"
                round
                class="license-tag"
              >
                {{ comp }}
              </NTag>
            </div>
          </div>
        </div>
      </NScrollbar>
    </NModal>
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

.lang-select {
  width: 180px;
  flex-shrink: 0;
}

/* 开源许可弹窗 */
.licenses-modal {
  width: 600px;
  max-width: 90vw;
}

.licenses-content {
  padding: 4px;
}

.license-section {
  margin-bottom: 20px;
}

.license-section:last-child {
  margin-bottom: 0;
}

.license-section-title {
  font-size: 14px;
  font-weight: 600;
  margin-bottom: 8px;
}

.license-note {
  font-size: 12px;
  color: var(--n-text-color-3);
  line-height: 1.6;
  margin: 0 0 10px 0;
}

.license-list {
  display: flex;
  flex-direction: column;
  gap: 6px;
}

.license-item {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 13px;
  flex-wrap: wrap;
}

.license-name {
  font-weight: 500;
}

.license-desc {
  color: var(--n-text-color-3);
  font-size: 12px;
}

.license-tags {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}

.license-tag {
  font-size: 12px;
}
</style>
