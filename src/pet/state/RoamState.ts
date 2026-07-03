/**
 * 漫游状态（Roam）
 *
 * 行为：随机选择方向（左/右），以恒定速度行走，随机 2~5 秒后停下回到 idle。
 * 撞到屏幕边界时立即停下。
 */

import type { Facing, PetState, StateContext } from '../engine/types'

export class RoamState implements PetState {
  readonly name = 'roam'
  private timer = 0
  private walkDuration = 0
  /** 行走速度（px/frame，正值=右移，负值=左移） */
  private speed = 1.2

  enter(ctx: StateContext): void {
    this.timer = 0
    // 随机行走时长：2~5 秒
    this.walkDuration = 2000 + Math.random() * 3000
    // 随机方向
    const facing: Facing = Math.random() < 0.5 ? 1 : -1
    ctx.transform.facing = facing
    ctx.transform.vel.x = facing * this.speed
    ctx.transform.vel.y = 0
    ctx.playAnimation('walk')
  }

  update(ctx: StateContext, dt: number): void {
    this.timer += dt

    // 撞墙检测：速度被 Physics 清零 = 撞到边界
    if (ctx.transform.vel.x === 0) {
      ctx.setState('idle')
      return
    }

    // 到时间停下
    if (this.timer >= this.walkDuration) {
      ctx.setState('idle')
    }
  }

  exit(ctx: StateContext): void {
    ctx.transform.vel.x = 0
  }
}
