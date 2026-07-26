import { createRouter, createWebHashHistory, type RouteRecordRaw } from 'vue-router'

const routes: RouteRecordRaw[] = [
  {
    path: '/pet',
    name: 'pet',
    component: () => import('@/views/Pet.vue'),
    // 桌面伴侣窗口：不显示在侧边栏，独立透明窗口加载
    meta: { titleKey: 'menu.pet', standalone: true },
  },
  {
    path: '/',
    redirect: '/settings/metrics',
  },
  {
    path: '/settings',
    redirect: '/settings/metrics',
  },
  {
    path: '/settings/metrics',
    name: 'metrics',
    component: () => import('@/views/MetricsSettings.vue'),
    meta: { titleKey: 'menu.metrics', icon: 'i-ion-toggle' },
  },
  {
    path: '/settings/plugins',
    name: 'plugins',
    component: () => import('@/views/PluginSettings.vue'),
    meta: { titleKey: 'menu.plugins', icon: 'i-ion-options-outline' },
  },
  {
    path: '/settings/display',
    name: 'display',
    component: () => import('@/views/DisplaySettings.vue'),
    meta: { titleKey: 'menu.display', icon: 'i-ion-color-palette-outline' },
  },
  {
    path: '/settings/companion',
    name: 'companion',
    component: () => import('@/views/PetCompanion.vue'),
    meta: { titleKey: 'menu.pet_companion', icon: 'i-ion-heart-outline' },
  },
  {
    path: '/about',
    name: 'about',
    component: () => import('@/views/About.vue'),
    meta: { titleKey: 'menu.about', icon: 'i-ion-information-circle-outline' },
  },
]

const router = createRouter({
  // Tauri webview 加载本地静态文件，用 hash history 避免子路由 404 白屏。
  // （createWebHistory 需要 server fallback，dev 下 vite 有中间件兜底，
  //  但 release 下 tauri 加载的是静态 index.html，刷新/深链接子路由会 404）
  history: createWebHashHistory(),
  routes,
})

export default router
