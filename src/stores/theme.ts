import { defineStore } from 'pinia'
import { ref, watch } from 'vue'

type ThemeMode = 'light' | 'dark'

/**
 * 主题 store
 *
 * 跟随系统 prefers-color-scheme，用户可手动切换覆盖。
 * 切换时给 <html> 加 dark class（naive-ui 的 darkTheme 也会跟着响应）。
 */
export const useThemeStore = defineStore('theme', () => {
  const prefersDark = window.matchMedia('(prefers-color-scheme: dark)').matches
  const mode = ref<ThemeMode>(prefersDark ? 'dark' : 'light')

  // 跟随系统变化（除非用户手动切过，否则跟随）
  const systemDark = ref(prefersDark)
  window.matchMedia('(prefers-color-scheme: dark)').addEventListener('change', (e) => {
    systemDark.value = e.matches
    // 简单策略：永远跟随系统。如需"用户覆盖优先"，可加一个 userOverride 标记。
    mode.value = e.matches ? 'dark' : 'light'
  })

  watch(mode, (m) => {
    if (m === 'dark') {
      document.documentElement.classList.add('dark')
    } else {
      document.documentElement.classList.remove('dark')
    }
  }, { immediate: true })

  function toggle() {
    mode.value = mode.value === 'dark' ? 'light' : 'dark'
  }

  return { mode, toggle }
})
