/**
 * 待机状态（Idle）
 *
 * 行为：原地播放 standby 动画（呼吸/眨眼），随机 3~8 秒后切换到漫游。
 * 着地时速度清零，确保不会滑动。
 */

import type { PetState, StateContext } from '../engine/types'

export class IdleState implements PetState {
  readonly name = 'idle'
  private timer = 0
  private idleDuration = 0

  enter(ctx: StateContext): void {
    this.timer = 0
    // 随机待机时长：3~8 秒
    this.idleDuration = 3000 + Math.random() * 5000
    // 停止移动
    ctx.transform.vel.x = 0
    ctx.transform.vel.y = 0
    ctx.playAnimation('standby')
  }

  update(ctx: StateContext, dt: number): void {
    this.timer += dt
    if (this.timer >= this.idleDuration) {
      ctx.setState('roam')
    }
  }

  exit(_ctx: StateContext): void {}
}
