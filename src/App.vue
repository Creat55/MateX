<script setup lang="ts">
import { computed } from 'vue'
import { useRoute, useRouter } from 'vue-router'
import {
  NConfigProvider,
  NMessageProvider,
  NDialogProvider,
  NLayout,
  NLayoutSider,
  NLayoutContent,
  NMenu,
  NButton,
  darkTheme,
  type MenuOption,
} from 'naive-ui'
import { h } from 'vue'
import { useThemeStore } from '@/stores/theme'

const themeStore = useThemeStore()
const route = useRoute()
const router = useRouter()

// naive-ui 主题：跟随 themeStore.mode
const theme = computed(() => (themeStore.mode === 'dark' ? darkTheme : null))

// 侧边栏菜单（从 router 配置的 meta 生成）
const menuOptions = computed<MenuOption[]>(() => {
  const items: MenuOption[] = []
  for (const r of router.getRoutes()) {
    if (r.meta?.title) {
      items.push({
        label: r.meta.title as string,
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
</script>

<template>
  <NConfigProvider :theme="theme">
    <NMessageProvider>
      <NDialogProvider>
        <NLayout has-sider class="h-screen">
          <NLayoutSider
            bordered
            :width="200"
            :collapsed-width="0"
            show-trigger="bar"
            content-class="flex flex-col"
          >
            <div class="px-4 py-5 text-center text-lg font-medium border-b border-[var(--n-border-color)]">
              MateX
            </div>
            <NMenu
              :options="menuOptions"
              :value="activeKey"
              @update:value="handleMenuSelect"
              class="flex-1"
            />
            <div class="p-3 border-t border-[var(--n-border-color)]">
              <NButton quaternary block @click="themeStore.toggle()">
                <span :class="themeStore.mode === 'dark' ? 'i-ion-moon' : 'i-ion-sunny'" class="text-base mr-1 align-middle" />
                <span class="align-middle">{{ themeStore.mode === 'dark' ? '深色' : '浅色' }}</span>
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
html, body, #app {
  margin: 0;
  padding: 0;
  height: 100%;
  width: 100%;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, "Helvetica Neue",
    Arial, "Microsoft YaHei", sans-serif;
}

/* unocss 的 dark preset 用 .dark 类切换 */
.dark {
  color-scheme: dark;
}
</style>
