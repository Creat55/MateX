<script setup lang="ts">
import { computed, defineComponent, h, onMounted, onUnmounted, ref } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import { useI18n } from 'vue-i18n'
import {
  NConfigProvider,
  NMessageProvider,
  NDialogProvider,
  NLayout,
  NLayoutSider,
  NLayoutContent,
  NMenu,
  NButton,
  NScrollbar,
  darkTheme,
  useDialog,
  type MenuOption,
} from 'naive-ui'
import { listen } from '@tauri-apps/api/event'
import { useThemeStore } from '@/stores/theme'
import { getPluginLoadErrors } from '@/api'

const { t } = useI18n()
const themeStore = useThemeStore()
const route = useRoute()
const router = useRouter()

// naive-ui 主题：跟随 themeStore.mode
const theme = computed(() => (themeStore.mode === 'dark' ? darkTheme : null))

// 侧边栏菜单（从 router 配置的 meta 生成，排除 standalone 路由如桌面伴侣）
const menuOptions = computed<MenuOption[]>(() => {
  const items: MenuOption[] = []
  for (const r of router.getRoutes()) {
    if (r.meta?.titleKey && !r.meta?.standalone) {
      items.push({
        label: t(r.meta.titleKey as string),
        key: r.path,
        icon: r.meta.icon ? () => h('i', { class: r.meta.icon }) : undefined,
      })
    }
  }
  return items
})

const activeKey = computed(() => route.path)

function handleMenuSelect(key: string) {
  router.push(key)
}

// ============================================================
//  全局右键屏蔽：Tauri 窗口不应弹出浏览器式右键菜单
//  （包括保存图像、检查元素等）。对所有路由（含 standalone 桌面伴侣）生效。
// ============================================================
const preventContextMenu = (e: MouseEvent) => e.preventDefault()
onMounted(() => window.addEventListener('contextmenu', preventContextMenu))
onUnmounted(() => window.removeEventListener('contextmenu', preventContextMenu))

// ============================================================
//  全局事件监听组件（必须放在 NDialogProvider 内部才能用 useDialog）
//  - 主动 invoke 查询插件加载错误（避免 setup 阶段 emit 时前端还没注册 listener）
//  - 同时监听 plugin-load-error 事件作为补充
//  - 用弹窗展示错误，方便用户看到根因
// ============================================================
const GlobalEventListener = defineComponent({
  name: 'GlobalEventListener',
  setup() {
    const { t } = useI18n()
    const dialog = useDialog()
    let unlisten: (() => void) | null = null
    const shown = ref(false) // 避免重复弹窗

    function showErrors(errors: string[]) {
      if (errors.length === 0 || shown.value) return
      shown.value = true
      dialog.error({
        title: t('dialog.plugin_error_title', [errors.length]),
        content: () =>
          h(
            NScrollbar,
            { style: 'max-height: 50vh; white-space: pre-wrap; word-break: break-all;' },
            () => errors.map((e, i) => h('div', { style: 'margin-bottom: 8px;' }, `${i + 1}. ${e}`)),
          ),
        positiveText: t('common.confirm'),
        style: { width: '720px' },
        onClose: () => { shown.value = false },
        onPositiveClick: () => { shown.value = false },
      })
    }

    onMounted(async () => {
      // 主动查询（可靠，不依赖事件时序）
      try {
        const errors = await getPluginLoadErrors()
        showErrors(errors)
      } catch {
        // 命令未注册或后端未就绪，忽略
      }
      // 监听后续事件（如热重载后重新 emit）
      unlisten = await listen<string[]>('plugin-load-error', (event) => {
        if (event.payload && event.payload.length > 0) {
          showErrors(event.payload)
        }
      })
    })
    onUnmounted(() => unlisten?.())
    return () => null // 不渲染任何内容
  },
})
</script>

<template>
  <NConfigProvider :theme="theme">
    <!-- standalone 路由（如桌面伴侣窗口）：全屏渲染，不带侧边栏布局 -->
    <NMessageProvider v-if="route.meta?.standalone">
      <NDialogProvider>
        <GlobalEventListener />
        <RouterView />
      </NDialogProvider>
    </NMessageProvider>
    <!-- 普通路由：侧边栏 + 内容区布局 -->
    <NMessageProvider v-else>
      <NDialogProvider>
        <GlobalEventListener />
        <NLayout has-sider class="h-screen">
          <NLayoutSider bordered :width="200" :collapsed-width="0" show-trigger="bar" content-class="flex flex-col">
            <div class="px-4 py-5 text-center text-lg font-medium border-b border-[var(--n-border-color)]">
              Mate∞
            </div>
            <NMenu :options="menuOptions" :value="activeKey" @update:value="handleMenuSelect" class="flex-1" />
            <div class="p-3 border-t border-[var(--n-border-color)]">
              <NButton quaternary block @click="themeStore.toggle()">
                <span :class="themeStore.mode === 'dark' ? 'i-ion-moon' : 'i-ion-sunny'" class="text-base mr-1 align-middle" />
                <span class="align-middle">{{ themeStore.mode === 'dark' ? t('theme.dark') : t('theme.light') }}</span>
              </NButton>
            </div>
          </NLayoutSider>
          <NLayoutContent class="p-6">
            <RouterView />
          </NLayoutContent>
        </NLayout>
      </NDialogProvider>
    </NMessageProvider>
  </NConfigProvider>
</template>

<style>
/* 全局重置：让 #app 撑满窗口 */
html,
body,
#app {
  margin: 0;
  padding: 0;
  height: 100%;
  width: 100%;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue",
    Arial, "Microsoft YaHei", sans-serif;
}

/*
 * body 背景色由 CSS 直接控制（不依赖 naive-ui 的 JS 主题切换），
 * 避免 webview 默认白底在主题切换瞬间闪过。
 * 颜色值与 naive-ui 的 baseColor 对齐。
 */
body {
  background-color: #fff;
  transition: background-color 0.2s ease;
}

.dark body {
  background-color: #101014;
}

/* unocss 的 dark preset 用 .dark 类切换 */
.dark {
  color-scheme: dark;
}

/*
 * 主题切换防闪烁：切换瞬间给 <html> 加 .theme-transitioning 类，
 * 该类下所有元素的 transition 全部禁用，让颜色变化是瞬时的。
 * 下一帧由 JS 移除此类，恢复正常过渡动画。
 */
.theme-transitioning *,
.theme-transitioning *::before,
.theme-transitioning *::after {
  transition: none !important;
}
</style>
