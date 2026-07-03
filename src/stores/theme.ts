import { defineStore } from 'pinia'
import { ref, watch } from 'vue'

type ThemeMode = 'light' | 'dark'

/**
 * 主题 store
 *
 * 跟随系统 prefers-color-scheme，用户可手动切换覆盖。
 * 切换时给 <html> 加 dark class（naive-ui 的 darkTheme 也会跟着响应）。
 *
 * 防闪烁策略：
 *   切换主题时 naive-ui 的 CSS 变量会批量更新，如果元素有 transition: background-color 等，
 *   就会看到从旧色到新色的过渡动画——表现为整个页面"闪烁"。
 *   解决：切换瞬间给 <html> 加 .theme-transitioning 类，该类下所有元素禁用 transition，
 *   下一帧移除，让颜色变化是瞬时的而非动画的。
 *   同时 body 背景色由 CSS 直接控制（不依赖 naive-ui JS），避免 webview 默认白底闪过。
 */
export const useThemeStore = defineStore('theme', () => {
  const prefersDark = window.matchMedia('(prefers-color-scheme: dark)').matches
  const mode = ref<ThemeMode>(prefersDark ? 'dark' : 'light')

  // 跟随系统变化（除非用户手动切过，否则跟随）
  const systemDark = ref(prefersDark)
  window.matchMedia('(prefers-color-scheme: dark)').addEventListener('change', (e) => {
    systemDark.value = e.matches
    mode.value = e.matches ? 'dark' : 'light'
  })

  watch(mode, (m) => {
    // 1. 禁用所有 transition，避免颜色过渡动画（闪烁的根源）
    document.documentElement.classList.add('theme-transitioning')
    // 2. 切换 dark class
    if (m === 'dark') {
      document.documentElement.classList.add('dark')
    } else {
      document.documentElement.classList.remove('dark')
    }
    // 3. 下一帧移除 transition 禁用类，恢复正常动画
    requestAnimationFrame(() => {
      document.documentElement.classList.remove('theme-transitioning')
    })
  }, { immediate: true })

  function toggle() {
    mode.value = mode.value === 'dark' ? 'light' : 'dark'
  }

  return { mode, toggle }
})
