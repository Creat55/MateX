/**
 * 桌宠资产配置入口
 *
 * 配置契约：src/assets/ranger/pet-config.json（纯数据，可由美术/策划编辑）
 * URL 解析：通过 Vite import.meta.glob 把 file 名映射到打包后的实际 URL
 *
 * 新增动画只需：
 *   1. 把 png 放到 src/assets/ranger/ 目录
 *   2. 在 pet-config.json 的 animations 中添加一项
 */

import type { PetAssetDef } from './engine/types'
// 直接 import JSON（tsconfig 的 resolveJsonModule: true 已开启）
import petConfigJson from '@/assets/ranger/pet-config.json'

// Vite 静态分析：glob 加载 ranger 目录下所有 png，eager 模式直接返回 URL
const assetModules = import.meta.glob('../assets/ranger/*.png', {
  eager: true,
  query: '?url',
  import: 'default',
}) as Record<string, string>

export const PET_ASSET_DEF = petConfigJson as PetAssetDef

/**
 * 根据 file 名解析打包后的实际 URL。
 * 匹配逻辑：glob 返回的 key 以 '/' + file 结尾即视为命中。
 */
export function resolvePetAssetUrl(file: string): string {
  const suffix = '/' + file
  for (const [key, url] of Object.entries(assetModules)) {
    if (key.endsWith(suffix)) return url
  }
  return ''
}
