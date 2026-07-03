/**
 * 资产管理器：多动画 Sprite Sheet 加载 + 帧切片
 *
 * 约定（与 pet-config.json 对齐）：
 *  - 每个动画对应一个独立 png 文件（file 字段）
 *  - 单帧尺寸全局统一（frameWidth × frameHeight）
 *  - columns 由图片宽度 / frameWidth 自动推断（无需配置）
 *  - frames 是数字，加载时展开为 [0, 1, ..., frames-1] 序列
 *
 * 加载失败时回退到程序化生成的占位帧（保证引擎可用性）。
 */

import type { AnimationDef, PetAssetDef, Rect, RuntimeAnimation } from './types'

/** URL 解析器：把配置中的 file 名解析为打包后的实际 URL（由 petConfig 注入） */
export type UrlResolver = (file: string) => string

interface LoadedAnimation {
  image: HTMLImageElement | HTMLCanvasElement
  columns: number
  def: AnimationDef
}

export class SpriteSheet {
  private def: PetAssetDef
  private resolveUrl: UrlResolver
  private loaded: Map<string, LoadedAnimation> = new Map()

  constructor(def: PetAssetDef, resolveUrl: UrlResolver) {
    this.def = def
    this.resolveUrl = resolveUrl
  }

  /** 异步加载所有动画的 png（并行），失败则用程序化占位帧 */
  async load(): Promise<void> {
    const entries = Object.entries(this.def.animations)
    await Promise.all(
      entries.map(async ([name, animDef]) => {
        try {
          const url = this.resolveUrl(animDef.file)
          if (!url) throw new Error(`asset URL not found: ${animDef.file}`)
          const img = new Image()
          img.src = url
          await new Promise<void>((resolve, reject) => {
            img.onload = () => resolve()
            img.onerror = () => reject(new Error(`load ${animDef.file} failed`))
          })
          const columns = Math.floor(img.naturalWidth / this.def.frameWidth) || 1
          this.loaded.set(name, { image: img, columns, def: animDef })
        } catch (e) {
          console.warn(`[SpriteSheet] ${name} 加载失败，使用占位帧`, e)
          const canvas = generateProceduralSheet(this.def.frameWidth, this.def.frameHeight, animDef.frames)
          const columns = Math.floor(canvas.width / this.def.frameWidth) || 1
          this.loaded.set(name, { image: canvas, columns, def: animDef })
        }
      }),
    )
  }

  /** 获取动画运行时数据（帧序列 + fps + loop） */
  getAnimation(name: string): RuntimeAnimation | undefined {
    const a = this.loaded.get(name)
    if (!a) return undefined
    return {
      frames: Array.from({ length: a.def.frames }, (_, i) => i),
      fps: a.def.fps,
      loop: a.def.loop,
    }
  }

  /** 获取动画的图片源（供 Renderer drawImage 使用） */
  getSource(name: string): CanvasImageSource {
    const a = this.loaded.get(name)
    if (!a) throw new Error(`animation "${name}" not loaded`)
    return a.image
  }

  /** 根据动画名 + 帧索引计算在该动画 png 中的切片区域 */
  getFrameRect(name: string, frameIndex: number): Rect {
    const a = this.loaded.get(name)
    if (!a) throw new Error(`animation "${name}" not loaded`)
    const col = frameIndex % a.columns
    const row = Math.floor(frameIndex / a.columns)
    return {
      x: col * this.def.frameWidth,
      y: row * this.def.frameHeight,
      w: this.def.frameWidth,
      h: this.def.frameHeight,
    }
  }

  get frameWidth(): number {
    return this.def.frameWidth
  }

  get frameHeight(): number {
    return this.def.frameHeight
  }
}

// ---------------------------------------------------------------------
// 程序化占位 sprite sheet 生成器（加载失败时兜底）
// ---------------------------------------------------------------------

function generateProceduralSheet(fw: number, fh: number, frameCount: number): HTMLCanvasElement {
  const columns = Math.ceil(Math.sqrt(frameCount)) || 1
  const rows = Math.ceil(frameCount / columns) || 1
  const canvas = document.createElement('canvas')
  canvas.width = columns * fw
  canvas.height = rows * fh
  const ctx = canvas.getContext('2d')!
  ctx.imageSmoothingEnabled = false

  const r = Math.min(fw, fh) / 3
  for (let i = 0; i < frameCount; i++) {
    const col = i % columns
    const row = Math.floor(i / columns)
    const cx = col * fw + fw / 2
    const cy = row * fh + fh / 2
    // 圆形 blob
    ctx.fillStyle = '#7ec8e3'
    ctx.beginPath()
    ctx.arc(cx, cy, r, 0, Math.PI * 2)
    ctx.fill()
    // 眨眼（每 4 帧闭一次）
    ctx.fillStyle = '#333'
    const eyeY = cy - fh * 0.05
    if (i % 4 === 0) {
      ctx.fillRect(cx - fw * 0.12, eyeY - 1, fw * 0.08, 2)
      ctx.fillRect(cx + fw * 0.04, eyeY - 1, fw * 0.08, 2)
    } else {
      ctx.beginPath()
      ctx.arc(cx - fw * 0.08, eyeY, fw * 0.04, 0, Math.PI * 2)
      ctx.arc(cx + fw * 0.08, eyeY, fw * 0.04, 0, Math.PI * 2)
      ctx.fill()
    }
  }
  return canvas
}
