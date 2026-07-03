/**
 * 被抓取状态（Dragged）
 *
 * 行为：鼠标按下时进入，桌宠悬空播放挣扎动画。
 * 鼠标松开时由引擎切换到 fall（半空中）或 idle（地面上）。
 *
 * 此状态本身不做物理更新（位置由鼠标控制），
 * 引擎在拖拽期间直接设置 transform.pos。
 */

import type { PetState, StateContext } from '../engine/types'

export class DraggedState implements PetState {
  readonly name = 'dragged'

  enter(ctx: StateContext): void {
    ctx.transform.vel.x = 0
    ctx.transform.vel.y = 0
    ctx.playAnimation('dragged')
  }

  update(_ctx: StateContext, _dt: number): void {
    // 拖拽期间位置由引擎直接控制，状态本身不做任何事
  }

  exit(_ctx: StateContext): void {}
}
