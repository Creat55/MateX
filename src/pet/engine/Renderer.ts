/**
 * Canvas 2D 渲染器
 *
 * 职责：
 *  1. 用 drawImage 实现精准切片渲染（从指定图片源取帧画到画布）
 *  2. 处理水平翻转（facing = -1 时 ctx.scale(-1, 1)）
 *  3. 像素风保真：关闭抗锯齿（imageSmoothingEnabled = false）
 *  4. 像素级鼠标穿透支持：读取 (x, y) 位置的 Alpha 值
 *
 * 注意：context 用 willReadFrequently 优化频繁的 getImageData 调用。
 */

import type { Facing, Rect, Vec2 } from './types'

export class Renderer {
  private ctx: CanvasRenderingContext2D
  private canvas: HTMLCanvasElement

  constructor(canvas: HTMLCanvasElement) {
    this.canvas = canvas
    // willReadFrequently: 提示浏览器优化 getImageData 频繁读取（像素穿透用）
    const ctx = canvas.getContext('2d', { willReadFrequently: true })
    if (!ctx) throw new Error('Canvas 2D context unavailable')
    this.ctx = ctx
    this.ctx.imageSmoothingEnabled = false
  }

  /** 清空画布（透明背景，配合 Tauri 透明窗口） */
  clear(): void {
    this.ctx.clearRect(0, 0, this.canvas.width, this.canvas.height)
  }

  /**
   * 绘制单帧
   * @param source    图片源（从 SpriteSheet.getSource 取）
   * @param frameRect 在 sprite sheet 中的切片区域
   * @param pos       画布上的绘制位置（左上角）
   * @param facing    朝向（1=右, -1=左，左时水平镜像翻转）
   * @param scale     缩放倍数（默认 1，像素风放大用）
   */
  drawFrame(source: CanvasImageSource, frameRect: Rect, pos: Vec2, facing: Facing, scale = 1): void {
    const { ctx } = this
    const dw = frameRect.w * scale
    const dh = frameRect.h * scale

    ctx.save()
    if (facing === -1) {
      // 水平翻转：把原点移到绘制区域右侧，再 x 轴反转
      ctx.translate(pos.x + dw, pos.y)
      ctx.scale(-1, 1)
      ctx.drawImage(
        source,
        frameRect.x, frameRect.y, frameRect.w, frameRect.h,
        0, 0, dw, dh,
      )
    } else {
      ctx.drawImage(
        source,
        frameRect.x, frameRect.y, frameRect.w, frameRect.h,
        pos.x, pos.y, dw, dh,
      )
    }
    ctx.restore()
  }

  /**
   * 读取画布上 (x, y) 位置的像素 Alpha 值（0-255）。
   * 用于像素级鼠标穿透：Alpha=0 表示透明区域，鼠标应穿透到下层窗口。
   * 越界返回 0（视为透明）。
   */
  getPixelAlpha(x: number, y: number): number {
    if (x < 0 || y < 0 || x >= this.canvas.width || y >= this.canvas.height) {
      return 0
    }
    const data = this.ctx.getImageData(x, y, 1, 1).data
    return data[3]
  }
}
