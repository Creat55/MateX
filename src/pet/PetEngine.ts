/**
 * 桌宠引擎主入口
 *
 * 职责：
 *  1. 组合 SpriteSheet + Renderer + Animator + Physics + StateMachine
 *  2. 运行主循环（requestAnimationFrame）：状态更新 → 物理更新 → 动画更新 → 渲染
 *  3. 实现 StateContext 接口，供状态与引擎交互
 *  4. 处理鼠标事件：按下进入 dragged，松开进入 fall/idle
 *  5. 暴露 getPixelAlpha 给 Pet.vue 用于像素级鼠标穿透
 *
 * 架构关系：
 *   PetEngine 是唯一的"上帝对象"，持有所有模块引用。
 *   状态通过 StateContext 接口与引擎交互，不直接持有引擎引用（解耦）。
 *   主循环顺序：state.update → physics.update → animator.update → state 切换 → renderer.draw
 */

import { Animator } from './engine/Animator'
import { Physics } from './engine/Physics'
import { Renderer } from './engine/Renderer'
import { SpriteSheet, type UrlResolver } from './engine/SpriteSheet'
import type {
  PetAssetDef,
  PetState,
  PetTransform,
  Rect,
  StateContext,
} from './engine/types'
import { DraggedState } from './state/DraggedState'
import { FallState } from './state/FallState'
import { IdleState } from './state/IdleState'
import { RoamState } from './state/RoamState'

export class PetEngine implements StateContext {
  private sheet: SpriteSheet
  private renderer: Renderer
  private animator: Animator
  private physics: Physics

  /** 所有已注册的状态 */
  private states: Map<string, PetState> = new Map()
  /** 当前状态 */
  private currentState: PetState | null = null
  /** 下一帧要切换的状态（状态内调用 setState 时设置，主循环结束时统一切换） */
  private pendingState: string | null = null

  /** 桌宠变换状态 */
  transform: PetTransform

  /** 渲染缩放（64px 帧 × 1 = 64px 显示；像素风放大可调大） */
  private scale = 1
  /** 主循环是否运行 */
  private running = false
  /** 上一帧时间戳（用于计算 dt） */
  private lastTime = 0
  /** rAF 句柄 */
  private rafId = 0

  /** 每帧渲染后的钩子（外部注入，用于上报位置给 Rust 巡逻犬） */
  onAfterFrame: (() => void) | null = null

  /** 拖拽状态 */
  private dragging = false
  /** 拖拽时鼠标相对桌宠左上角的偏移（鼠标位置 - 桌宠位置） */
  private dragOffset = { x: 0, y: 0 }

  constructor(canvas: HTMLCanvasElement, def: PetAssetDef, resolveUrl: UrlResolver) {
    this.sheet = new SpriteSheet(def, resolveUrl)
    this.renderer = new Renderer(canvas)
    this.animator = new Animator(this.sheet)

    // 初始化物理：边界 = canvas 尺寸
    const bounds: Rect = { x: 0, y: 0, w: canvas.width, h: canvas.height }
    this.physics = new Physics(bounds, def.frameWidth, def.frameHeight, this.scale)

    // 初始变换：放在地面中间
    const groundY = this.physics.getGroundY()
    this.transform = {
      pos: { x: (canvas.width - def.frameWidth * this.scale) / 2, y: groundY },
      vel: { x: 0, y: 0 },
      facing: 1,
    }

    // 注册基础状态
    this.registerState(new IdleState())
    this.registerState(new RoamState())
    this.registerState(new FallState())
    this.registerState(new DraggedState())
  }

  /** 异步初始化：加载 sprite sheet */
  async init(): Promise<void> {
    await this.sheet.load()
  }

  /** 启动主循环 */
  start(): void {
    if (this.running) return
    this.running = true
    this.lastTime = performance.now()
    // 初始状态：idle
    this.setState('idle')
    this.loop(this.lastTime)
  }

  /** 停止主循环 */
  stop(): void {
    this.running = false
    if (this.rafId) cancelAnimationFrame(this.rafId)
  }

  /** 注册状态 */
  private registerState(state: PetState): void {
    this.states.set(state.name, state)
  }

  // ----- StateContext 接口实现 -----

  playAnimation(name: string): void {
    this.animator.play(name)
  }

  setState(name: string): void {
    if (this.currentState?.name === name) return
    this.pendingState = name
  }

  getBounds(): Rect {
    return this.physics.getBounds()
  }

  isGrounded(): boolean {
    return this.physics.isGrounded(this.transform)
  }

  getGroundY(): number {
    return this.physics.getGroundY()
  }

  // ----- 鼠标交互 -----

  /**
   * 鼠标按下：进入拖拽状态。
   * 计算鼠标相对桌宠左上角的偏移，后续 mousemove 时用。
   * 注意：调用方应先通过 isPointOnPet 判断鼠标是否在宠物像素上。
   */
  handleMouseDown(canvasX: number, canvasY: number): void {
    const petX = this.transform.pos.x
    const petY = this.transform.pos.y
    const petW = this.sheet.frameWidth * this.scale
    const petH = this.sheet.frameHeight * this.scale

    // 点击在桌宠范围内才开始拖拽
    if (canvasX >= petX && canvasX <= petX + petW && canvasY >= petY && canvasY <= petY + petH) {
      this.dragging = true
      this.dragOffset.x = canvasX - petX
      this.dragOffset.y = canvasY - petY
      this.setState('dragged')
    }
  }

  /**
   * 鼠标移动：拖拽时更新桌宠位置。
   */
  handleMouseMove(canvasX: number, canvasY: number): void {
    if (!this.dragging) return
    this.transform.pos.x = canvasX - this.dragOffset.x
    this.transform.pos.y = canvasY - this.dragOffset.y
  }

  /**
   * 鼠标松开：脱离拖拽，进入 fall（半空中）或 idle（地面上）。
   */
  handleMouseUp(): void {
    if (!this.dragging) return
    this.dragging = false
    if (this.isGrounded()) {
      this.setState('idle')
    } else {
      this.setState('fall')
    }
  }

  /**
   * 读取画布 (x, y) 位置的像素 Alpha 值。
   * 供 Pet.vue 实现像素级鼠标穿透（Alpha=0 穿透，Alpha>0 接收点击）。
   */
  getPixelAlpha(x: number, y: number): number {
    return this.renderer.getPixelAlpha(x, y)
  }

  /** 当前是否正在拖拽 */
  isDragging(): boolean {
    return this.dragging
  }

  /** 桌宠帧宽度（逻辑像素，未缩放） */
  get frameWidth(): number {
    return this.sheet.frameWidth
  }

  /** 桌宠帧高度（逻辑像素，未缩放） */
  get frameHeight(): number {
    return this.sheet.frameHeight
  }

  /** 渲染缩放倍数 */
  get scaleValue(): number {
    return this.scale
  }

  /**
   * 判断点是否在桌宠矩形内（用于 mousedown 时过滤空白区域点击）。
   * 注意：穿透由 Rust AABB 控制，此处仅做矩形检测辅助。
   */
  isPointInPet(x: number, y: number): boolean {
    const px = this.transform.pos.x
    const py = this.transform.pos.y
    const w = this.sheet.frameWidth * this.scale
    const h = this.sheet.frameHeight * this.scale
    return x >= px && x <= px + w && y >= py && y <= py + h
  }

  // ----- 主循环 -----

  private loop = (timestamp: number): void => {
    if (!this.running) return

    const dt = Math.min(timestamp - this.lastTime, 100) // 防止切后台回来 dt 过大
    this.lastTime = timestamp

    // 1. 状态更新
    if (this.currentState) {
      this.currentState.update(this, dt)
    }

    // 2. 物理更新（dragged 状态跳过物理，位置由鼠标控制）
    if (this.currentState?.name !== 'dragged') {
      this.physics.update(this.transform, dt)
    }

    // 3. 动画更新
    this.animator.update(dt)

    // 4. 状态切换（在 update/physics 之后，渲染之前统一处理）
    if (this.pendingState) {
      const next = this.states.get(this.pendingState)
      if (next) {
        this.currentState?.exit(this)
        this.currentState = next
        this.currentState.enter(this)
      }
      this.pendingState = null
    }

    // 5. 渲染：从当前动画取图片源 + 帧切片
    this.renderer.clear()
    const animName = this.animator.currentAnimation
    if (animName) {
      const source = this.sheet.getSource(animName)
      const frameRect = this.sheet.getFrameRect(animName, this.animator.getCurrentFrame())
      this.renderer.drawFrame(source, frameRect, this.transform.pos, this.transform.facing, this.scale)
    }

    // 6. 帧后钩子（外部注入，用于上报位置给 Rust 巡逻犬）
    this.onAfterFrame?.()

    this.rafId = requestAnimationFrame(this.loop)
  }
}
