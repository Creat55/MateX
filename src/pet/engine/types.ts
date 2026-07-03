/**
 * Sprite 引擎核心类型定义
 *
 * 设计原则：数据结构极简，逻辑状态解耦。
 * 资产配置采用「每动画一图」约定：每个动画对应一个独立 png sprite sheet，
 * 配置通过 JSON 描述（见 src/assets/ranger/pet-config.json）。
 */

/** 二维向量（位置、速度通用） */
export interface Vec2 {
  x: number
  y: number
}

/** 矩形区域（帧切片、碰撞盒通用） */
export interface Rect {
  x: number
  y: number
  w: number
  h: number
}

/** 朝向：1 = 面向右，-1 = 面向左 */
export type Facing = 1 | -1

/**
 * 单个动画配置（对应一个独立 png sprite sheet 文件）
 * 与 pet-config.json 中的字段一一对应。
 */
export interface AnimationDef {
  /** png 文件名（相对 spriteSheet 目录，如 "standby.png"） */
  file: string
  /** 帧数（数字，运行时自动生成 [0, 1, ..., frames-1] 序列） */
  frames: number
  /** 动画帧率（fps），独立于渲染帧率 */
  fps: number
  /** 是否循环播放（true=循环, false=单次播完停留末帧） */
  loop: boolean
}

/**
 * 桌宠资产配置（JSON 格式，描述如何切分各动画的 sprite sheet）
 * 每个动画是独立 png，columns 由图片宽度 / frameWidth 自动推断。
 */
export interface PetAssetDef {
  /** 资产目录（相对 src，如 "assets/ranger/"） */
  spriteSheet: string
  /** 单帧宽度（像素） */
  frameWidth: number
  /** 单帧高度（像素） */
  frameHeight: number
  /** 动画定义表（key = 动画名） */
  animations: Record<string, AnimationDef>
}

/**
 * 运行时动画数据（SpriteSheet 加载后返回给 Animator 使用）
 * 把 frames 数字展开为数组，供 Animator 按索引取帧。
 */
export interface RuntimeAnimation {
  /** 帧索引序列 [0, 1, ..., frames-1] */
  frames: number[]
  /** 帧率 */
  fps: number
  /** 是否循环 */
  loop: boolean
}

/** 桌宠的物理变换状态（位置、速度、朝向） */
export interface PetTransform {
  pos: Vec2
  vel: Vec2
  facing: Facing
}

/**
 * 状态机接口：每个状态需实现这三个方法。
 * 引擎在状态切换时自动调用 enter/exit，每帧调用 update。
 */
export interface PetState {
  readonly name: string
  enter(ctx: StateContext): void
  update(ctx: StateContext, dt: number): void
  exit(ctx: StateContext): void
}

/**
 * 状态机上下文：状态通过这个接口与引擎交互。
 * 避免状态直接持有引擎引用，保持解耦。
 */
export interface StateContext {
  transform: PetTransform
  playAnimation(name: string): void
  setState(name: string): void
  getBounds(): Rect
  isGrounded(): boolean
  getGroundY(): number
}
