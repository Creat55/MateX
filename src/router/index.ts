import { createRouter, createWebHistory, type RouteRecordRaw } from 'vue-router'

const routes: RouteRecordRaw[] = [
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
    meta: { title: '指标开关', icon: 'i-ion-toggle' },
  },
  // ===== 未来扩展占位 =====
  // {
  //   path: '/settings/display',
  //   name: 'display',
  //   component: () => import('@/views/DisplaySettings.vue'),
  //   meta: { title: '显示设置', icon: 'i-ion-color-palette-outline' },
  // },
  // {
  //   path: '/settings/about',
  //   name: 'about',
  //   component: () => import('@/views/About.vue'),
  //   meta: { title: '关于', icon: 'i-ion-information-circle-outline' },
  // },
]

const router = createRouter({
  history: createWebHistory(),
  routes,
})

export default router
