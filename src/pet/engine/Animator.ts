/**
 * 动画控制器
 *
 * 职责：
 *  1. 管理当前播放的动画（从 SpriteSheet 查询帧序列）
 *  2. 帧率控制：独立于渲染帧率（渲染 60fps，动画只需 15fps）
 *  3. 播放模式：loop=true 循环 / loop=false 单次播完停留末帧
 *
 * 时间累积法：每帧累加 dt，达到帧间隔（1000/fps）时推进一帧。
 * 这样动画速度不受渲染帧率波动影响。
 */

import type { RuntimeAnimation } from './types'
import type { SpriteSheet } from './SpriteSheet'

export class Animator {
  private sheet: SpriteSheet
  private currentAnim: RuntimeAnimation | null = null
  private currentName = ''
  /** 当前帧在动画帧序列中的索引 */
  private frameIndex = 0
  /** 时间累积器（毫秒） */
  private accumulator = 0
  /** 动画是否已播完（loop=false 模式用） */
  private finished = false
  /** 动画播完回调（loop=false 模式用） */
  private onComplete: (() => void) | null = null

  constructor(sheet: SpriteSheet) {
    this.sheet = sheet
  }

  /**
   * 播放指定动画。若与当前动画相同则不重启（避免循环动画被重置）。
   * @param name  动画名称
   * @param force 是否强制重启（即使同名也从头播）
   */
  play(name: string, force = false): void {
    if (!force && this.currentName === name) return
    const anim = this.sheet.getAnimation(name)
    if (!anim) {
      console.warn(`[Animator] 动画不存在: ${name}`)
      return
    }
    this.currentAnim = anim
    this.currentName = name
    this.frameIndex = 0
    this.accumulator = 0
    this.finished = false
  }

  /**
   * 每帧更新：推进动画时间。
   * @param dt 距上一帧的毫秒数
   */
  update(dt: number): void {
    if (!this.currentAnim || this.finished) return

    this.accumulator += dt
    const frameInterval = 1000 / this.currentAnim.fps

    while (this.accumulator >= frameInterval) {
      this.accumulator -= frameInterval
      this.advanceFrame()
    }
  }

  /** 获取当前应显示的帧索引（动画内的相对序号） */
  getCurrentFrame(): number {
    if (!this.currentAnim) return 0
    return this.currentAnim.frames[this.frameIndex]
  }

  /** 当前动画是否播完（loop=false） */
  isFinished(): boolean {
    return this.finished
  }

  /** 注册动画播完回调（loop=false 模式触发） */
  onComplete_(cb: () => void): void {
    this.onComplete = cb
  }

  /** 当前动画名 */
  get currentAnimation(): string {
    return this.currentName
  }

  /** 推进一帧（loop=true 循环，loop=false 末帧停留） */
  private advanceFrame(): void {
    const anim = this.currentAnim!
    const len = anim.frames.length

    if (anim.loop) {
      this.frameIndex = (this.frameIndex + 1) % len
    } else {
      if (this.frameIndex < len - 1) {
        this.frameIndex++
      } else {
        this.finished = true
        this.onComplete?.()
      }
    }
  }
}
