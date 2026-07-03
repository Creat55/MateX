/**
 * 物理与空间系统
 *
 * 职责：
 *  1. 简易重力：每帧对 Y 轴速度施加加速度
 *  2. 屏幕碰撞检测：防止桌宠走出活动范围
 *  3. 地面判定：y >= groundY 时视为着地（停止下落）
 *
 * 物理参数采用"像素/毫秒"单位，与 dt（毫秒）配合，
 * 避免不同渲染帧率下物理速度不一致。
 */

import type { PetTransform, Rect } from './types'

export class Physics {
  /** 重力加速度（px/ms²） */
  private gravity: number
  /** 活动边界（桌宠可移动的区域，通常 = 窗口客户区） */
  private bounds: Rect
  /** 地面 Y 坐标（桌宠底部对齐线 = bounds.bottom - frameHeight） */
  private groundY: number
  /** 桌宠帧尺寸（用于计算地面位置和边界碰撞） */
  private frameW: number
  private frameH: number
  /** 渲染缩放倍数（帧尺寸 × scale = 实际占用像素） */
  private scale: number

  constructor(bounds: Rect, frameW: number, frameH: number, scale: number, gravity = 0.0015) {
    this.bounds = bounds
    this.frameW = frameW
    this.frameH = frameH
    this.scale = scale
    this.gravity = gravity
    this.groundY = this.computeGroundY()
  }

  /** 更新活动边界（窗口大小变化时调用） */
  setBounds(bounds: Rect): void {
    this.bounds = bounds
    this.groundY = this.computeGroundY()
  }

  /** 计算地面 Y 坐标（桌宠底部贴住 bounds 底部） */
  private computeGroundY(): number {
    return this.bounds.h - this.frameH * this.scale
  }

  /** 获取地面 Y 坐标 */
  getGroundY(): number {
    return this.groundY
  }

  /** 检测桌宠是否在地面上（pos.y >= groundY） */
  isGrounded(t: PetTransform): boolean {
    return t.pos.y >= this.groundY - 0.5
  }

  /**
   * 应用物理：重力 + 位置积分 + 边界碰撞
   * @param t  桌宠变换状态（会被原地修改）
   * @param dt 距上一帧的毫秒数
   */
  update(t: PetTransform, dt: number): void {
    const dtSec = dt / 1000

    // 1. 重力：仅当不在地面时施加 Y 轴加速度
    if (!this.isGrounded(t)) {
      t.vel.y += this.gravity * dt
    }

    // 2. 位置积分：pos += vel * dt
    t.pos.x += t.vel.x * dtSec * 60 // 转换为 px/frame 级别的速度感
    t.pos.y += t.vel.y * dtSec * 60

    // 3. 地面碰撞：着地时停止下落
    if (t.pos.y >= this.groundY) {
      t.pos.y = this.groundY
      t.vel.y = 0
    }

    // 4. 左右边界碰撞：撞墙时停下 + 反向（可选）
    const scaledW = this.frameW * this.scale
    if (t.pos.x < this.bounds.x) {
      t.pos.x = this.bounds.x
      t.vel.x = 0
    } else if (t.pos.x + scaledW > this.bounds.x + this.bounds.w) {
      t.pos.x = this.bounds.x + this.bounds.w - scaledW
      t.vel.x = 0
    }
  }

  /** 获取活动边界 */
  getBounds(): Rect {
    return this.bounds
  }
}
