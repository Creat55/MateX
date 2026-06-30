import { invoke } from '@tauri-apps/api/core'

// ====== 类型定义（与后端 PluginView / MetricView 对齐） ======
export interface MetricView {
  id: string
  name: string
  description: string
  enabled: boolean
}

export interface PluginView {
  id: string
  name: string
  version: string
  author: string
  description: string
  metrics: MetricView[]
}

// ====== API 封装 ======
export function getPlugins(): Promise<PluginView[]> {
  return invoke<PluginView[]>('get_plugins')
}

export function getMetricEnabled(): Promise<Record<string, boolean>> {
  return invoke<Record<string, boolean>>('get_metric_enabled')
}

export function setMetricEnabled(metrics: Record<string, boolean>): Promise<void> {
  return invoke<void>('set_metric_enabled', { metrics })
}
