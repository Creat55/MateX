/**
 * 坠落状态（Fall）
 *
 * 行为：在半空中被松开时进入，自由落体直到着地。
 * 着地后切换到 idle。
 * Physics 系统每帧施加重力，此状态只需检测着地。
 */

import type { PetState, StateContext } from '../engine/types'

export class FallState implements PetState {
  readonly name = 'fall'

  enter(ctx: StateContext): void {
    // 水平速度清零（垂直速度由 Physics 重力接管）
    ctx.transform.vel.x = 0
    ctx.playAnimation('fall')
  }

  update(ctx: StateContext, _dt: number): void {
    // 着地检测由 Physics 处理位置，这里只需检查是否到地面
    if (ctx.isGrounded()) {
      ctx.transform.vel.y = 0
      ctx.setState('idle')
    }
  }

  exit(_ctx: StateContext): void {}
}
