/**
 * VRM 程序化关键帧动作系统。
 *
 * 设计参考 Mate Engine 的 PET_HAPPY / PET_SHY_POINT / PET_DANCING 等动画：
 *  - 每个动作是一组关键帧（keyframes），每帧记录某一时刻的骨骼姿态快照
 *  - 播放时在关键帧之间用 cosine easing 插值，产生流畅的运动轨迹
 *  - 一次性动作：fade in → 沿轨迹运动 → fade out → 回基础姿态
 *  - 循环动作（dance/sit）：elapsed % duration 循环播放，直到切换
 *
 * 与静态姿态（旧实现）的区别：
 *  - 旧：把骨骼设到固定角度，仅 fade in/out 权重变化 → "挥手"只是抬手不动
 *  - 新：关键帧定义真实运动轨迹 → "挥手"手臂抬起后手部左右挥动 3 次
 *
 * 坐标系（VRM，X 右 Y 上 Z 前，模型面朝 +Z）：
 *  - leftUpperArm  Z+: 手臂下垂/向身内（BASE_POSE=+1.22≈70°）
 *  - rightUpperArm Z-: 手臂下垂/向身内（BASE_POSE=-1.22）
 *  - upperArm X+: 手臂前抬；lowerArm X-: 小臂弯曲
 *  - head X+: 低头；head Y+: 左转；head Z+: 左倾
 *  - spine X+: 前弯；spine Y+: 左转；spine Z+: 左倾
 */

import type { VRM } from '@pixiv/three-vrm'

/** 骨骼名称类型（VRM humanoid 标准骨骼名） */
type BoneName =
  | 'hips' | 'spine' | 'chest' | 'upperChest' | 'neck' | 'head'
  | 'leftShoulder' | 'rightShoulder'
  | 'leftUpperArm' | 'rightUpperArm'
  | 'leftLowerArm' | 'rightLowerArm'
  | 'leftHand' | 'rightHand'
  | 'leftUpperLeg' | 'rightUpperLeg'
  | 'leftLowerLeg' | 'rightLowerLeg'
  | 'leftFoot' | 'rightFoot'

/** 一个骨骼的目标旋转（欧拉角，弧度），相对基础姿态的偏移 */
interface BoneRotation {
  bone: BoneName
  rotation: [number, number, number]
}

/** 关键帧：某一时刻的骨骼姿态快照 */
interface MotionKeyframe {
  /** 相对动作开始的时间（秒） */
  time: number
  /** 该时刻的目标骨骼旋转（相对基础姿态的偏移，未列出的骨骼保持基础姿态） */
  poses: BoneRotation[]
}

/** 动作定义 */
export interface MotionDef {
  name: string
  /** 是否循环（dance/sit 循环，其他一次性） */
  loop: boolean
  /** 总时长（秒）。一次性动作=完整轨迹时长；循环动作=单循环周期时长 */
  duration: number
  fadeIn: number
  fadeOut: number
  /** 关键帧序列（time 严格递增，首帧 time=0，末帧 time=duration） */
  keyframes: MotionKeyframe[]
  /** 动作期间的表情（可选） */
  expression?: { name: string; weight: number }
}

/**
 * 基础姿态：手臂自然下垂（修正 VRM T-pose）。
 *
 * VRM 默认 T-pose 双臂平伸，把 upperArm 绕 Z 轴旋转约 ±70° 让手臂下垂。
 * 每帧渲染时先应用基础姿态，再用动作权重叠加关键帧姿态。
 */
const BASE_POSE: BoneRotation[] = [
  { bone: 'leftUpperArm', rotation: [0, 0, 1.22] },
  { bone: 'rightUpperArm', rotation: [0, 0, -1.22] },
  { bone: 'leftLowerArm', rotation: [0, 0, -0.15] },
  { bone: 'rightLowerArm', rotation: [0, 0, 0.15] },
  { bone: 'leftHand', rotation: [0, 0, -0.05] },
  { bone: 'rightHand', rotation: [0, 0, 0.05] },
]

/** 辅助：构造单个骨骼旋转 */
function b(bone: BoneName, x: number, y: number, z: number): BoneRotation {
  return { bone, rotation: [x, y, z] }
}

/**
 * 预定义动作库（关键帧驱动）。
 *
 * 每个动作的关键帧经过精心设计，让实际运动与动作名称/描述匹配：
 *  - wave: 右臂抬起后手部左右挥动 3 次
 *  - nod: 头部连续点两次
 *  - shakehead: 头部左右摇 3 次
 *  - happy: 双臂上举 + 身体小跳
 *  - shy: 双手抬到脸前 + 头微低左右晃
 *  - thinking: 右手托下巴 + 头微歪
 *  - surprised: 双臂快速张开 + 头后仰
 *  - dance: 身体左右摆 + 双臂交替舞动（循环）
 *  - sit: 腿弯曲坐姿 + 呼吸起伏（循环）
 *  - bow: 身体前倾鞠躬后回正
 */
export const MOTION_LIBRARY: Record<string, MotionDef> = {
  /** 挥手：右臂抬起，手部左右挥动 3 次 */
  wave: {
    name: 'wave',
    loop: false,
    duration: 2.0,
    fadeIn: 0.2,
    fadeOut: 0.3,
    keyframes: [
      { time: 0.0, poses: [] },
      // 右臂抬起呈挥手姿态
      { time: 0.3, poses: [
        b('rightUpperArm', -0.3, 0, -0.25),
        b('rightLowerArm', -1.2, 0, 0.2),
        b('rightHand', 0, 0, -0.2),
      ]},
      // 手向左挥
      { time: 0.55, poses: [
        b('rightUpperArm', -0.3, 0, -0.25),
        b('rightLowerArm', -1.2, 0.35, 0.2),
        b('rightHand', 0, 0.5, -0.2),
      ]},
      // 手向右挥
      { time: 0.8, poses: [
        b('rightUpperArm', -0.3, 0, -0.25),
        b('rightLowerArm', -1.2, -0.35, 0.2),
        b('rightHand', 0, -0.5, -0.2),
      ]},
      // 手向左挥
      { time: 1.05, poses: [
        b('rightUpperArm', -0.3, 0, -0.25),
        b('rightLowerArm', -1.2, 0.35, 0.2),
        b('rightHand', 0, 0.5, -0.2),
      ]},
      // 手向右挥
      { time: 1.3, poses: [
        b('rightUpperArm', -0.3, 0, -0.25),
        b('rightLowerArm', -1.2, -0.35, 0.2),
        b('rightHand', 0, -0.5, -0.2),
      ]},
      // 手向左挥
      { time: 1.55, poses: [
        b('rightUpperArm', -0.3, 0, -0.25),
        b('rightLowerArm', -1.2, 0.3, 0.2),
        b('rightHand', 0, 0.4, -0.2),
      ]},
      // 开始放下
      { time: 1.8, poses: [
        b('rightUpperArm', -0.1, 0, -0.5),
        b('rightLowerArm', -0.5, 0, 0.1),
      ]},
      { time: 2.0, poses: [] },
    ],
    expression: { name: 'happy', weight: 0.7 },
  },

  /** 点头：头部连续点两次 */
  nod: {
    name: 'nod',
    loop: false,
    duration: 0.8,
    fadeIn: 0.1,
    fadeOut: 0.15,
    keyframes: [
      { time: 0.0, poses: [] },
      // 第一次点头
      { time: 0.15, poses: [
        b('head', 0.35, 0, 0),
        b('neck', 0.15, 0, 0),
      ]},
      { time: 0.3, poses: [] },
      // 第二次点头
      { time: 0.45, poses: [
        b('head', 0.35, 0, 0),
        b('neck', 0.15, 0, 0),
      ]},
      { time: 0.6, poses: [] },
      { time: 0.8, poses: [] },
    ],
    expression: { name: 'relaxed', weight: 0.4 },
  },

  /** 摇头：头部左右摇 3 次 */
  shakehead: {
    name: 'shakehead',
    loop: false,
    duration: 1.2,
    fadeIn: 0.15,
    fadeOut: 0.2,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.15, poses: [b('head', 0, 0.45, 0), b('neck', 0, 0.15, 0)] },
      { time: 0.3, poses: [b('head', 0, -0.45, 0), b('neck', 0, -0.15, 0)] },
      { time: 0.45, poses: [b('head', 0, 0.45, 0), b('neck', 0, 0.15, 0)] },
      { time: 0.6, poses: [b('head', 0, -0.45, 0), b('neck', 0, -0.15, 0)] },
      { time: 0.75, poses: [b('head', 0, 0.3, 0), b('neck', 0, 0.1, 0)] },
      { time: 0.9, poses: [] },
      { time: 1.2, poses: [] },
    ],
    expression: { name: 'sad', weight: 0.3 },
  },

  /** 高兴：双臂上举 + 身体小跳 */
  happy: {
    name: 'happy',
    loop: false,
    duration: 1.5,
    fadeIn: 0.15,
    fadeOut: 0.3,
    keyframes: [
      { time: 0.0, poses: [] },
      // 双臂开始上举
      { time: 0.2, poses: [
        b('leftUpperArm', 0, 0, 0.6),
        b('rightUpperArm', 0, 0, -0.6),
        b('leftLowerArm', -0.3, 0, 0),
        b('rightLowerArm', -0.3, 0, 0),
      ]},
      // 双臂高举 + 身体上抬（模拟小跳）
      { time: 0.4, poses: [
        b('leftUpperArm', -0.2, 0, 0.3),
        b('rightUpperArm', -0.2, 0, -0.3),
        b('leftLowerArm', -0.5, 0, 0),
        b('rightLowerArm', -0.5, 0, 0),
        b('hips', 0, 0, 0),
        b('spine', -0.05, 0, 0),
      ]},
      // 小跳顶点：hips 抬高
      { time: 0.6, poses: [
        b('leftUpperArm', -0.2, 0, 0.2),
        b('rightUpperArm', -0.2, 0, -0.2),
        b('leftLowerArm', -0.6, 0, 0),
        b('rightLowerArm', -0.6, 0, 0),
        b('spine', -0.08, 0, 0),
        b('head', -0.1, 0, 0),
      ]},
      // 落回
      { time: 0.85, poses: [
        b('leftUpperArm', 0, 0, 0.5),
        b('rightUpperArm', 0, 0, -0.5),
        b('leftLowerArm', -0.4, 0, 0),
        b('rightLowerArm', -0.4, 0, 0),
      ]},
      // 再次上举
      { time: 1.1, poses: [
        b('leftUpperArm', -0.2, 0, 0.3),
        b('rightUpperArm', -0.2, 0, -0.3),
        b('leftLowerArm', -0.5, 0, 0),
        b('rightLowerArm', -0.5, 0, 0),
      ]},
      // 开始放下
      { time: 1.3, poses: [
        b('leftUpperArm', 0, 0, 0.7),
        b('rightUpperArm', 0, 0, -0.7),
        b('leftLowerArm', -0.2, 0, 0),
        b('rightLowerArm', -0.2, 0, 0),
      ]},
      { time: 1.5, poses: [] },
    ],
    expression: { name: 'happy', weight: 1.0 },
  },

  /** 害羞：双手抬到脸前 + 头微低左右晃 */
  shy: {
    name: 'shy',
    loop: false,
    duration: 2.0,
    fadeIn: 0.3,
    fadeOut: 0.4,
    keyframes: [
      { time: 0.0, poses: [] },
      // 双手抬到脸前
      { time: 0.4, poses: [
        b('leftUpperArm', 0, 0, 0.45),
        b('rightUpperArm', 0, 0, -0.45),
        b('leftLowerArm', -1.3, 0.2, 0),
        b('rightLowerArm', -1.3, -0.2, 0),
        b('leftHand', -0.3, 0, 0),
        b('rightHand', -0.3, 0, 0),
        b('head', 0.15, 0, 0),
      ]},
      // 头微低 + 右倾
      { time: 0.7, poses: [
        b('leftUpperArm', 0, 0, 0.45),
        b('rightUpperArm', 0, 0, -0.45),
        b('leftLowerArm', -1.3, 0.2, 0),
        b('rightLowerArm', -1.3, -0.2, 0),
        b('leftHand', -0.3, 0, 0),
        b('rightHand', -0.3, 0, 0),
        b('head', 0.2, 0, -0.12),
      ]},
      // 头转回中 + 微晃
      { time: 1.0, poses: [
        b('leftUpperArm', 0, 0, 0.45),
        b('rightUpperArm', 0, 0, -0.45),
        b('leftLowerArm', -1.3, 0.2, 0),
        b('rightLowerArm', -1.3, -0.2, 0),
        b('leftHand', -0.3, 0, 0),
        b('rightHand', -0.3, 0, 0),
        b('head', 0.18, 0, 0),
      ]},
      // 头左倾
      { time: 1.3, poses: [
        b('leftUpperArm', 0, 0, 0.45),
        b('rightUpperArm', 0, 0, -0.45),
        b('leftLowerArm', -1.3, 0.2, 0),
        b('rightLowerArm', -1.3, -0.2, 0),
        b('leftHand', -0.3, 0, 0),
        b('rightHand', -0.3, 0, 0),
        b('head', 0.2, 0, 0.12),
      ]},
      // 头回中
      { time: 1.6, poses: [
        b('leftUpperArm', 0, 0, 0.45),
        b('rightUpperArm', 0, 0, -0.45),
        b('leftLowerArm', -1.3, 0.2, 0),
        b('rightLowerArm', -1.3, -0.2, 0),
        b('leftHand', -0.3, 0, 0),
        b('rightHand', -0.3, 0, 0),
        b('head', 0.18, 0, 0),
      ]},
      // 开始放下
      { time: 1.8, poses: [
        b('leftUpperArm', 0, 0, 0.7),
        b('rightUpperArm', 0, 0, -0.7),
        b('leftLowerArm', -0.7, 0.1, 0),
        b('rightLowerArm', -0.7, -0.1, 0),
        b('head', 0.1, 0, 0),
      ]},
      { time: 2.0, poses: [] },
    ],
    expression: { name: 'happy', weight: 0.5 },
  },

  /** 思考：右手托下巴 + 头微歪，期间微微点头 */
  thinking: {
    name: 'thinking',
    loop: false,
    duration: 2.5,
    fadeIn: 0.3,
    fadeOut: 0.4,
    keyframes: [
      { time: 0.0, poses: [] },
      // 右手抬到下巴
      { time: 0.5, poses: [
        b('rightUpperArm', 0, 0, -0.3),
        b('rightLowerArm', -1.5, -0.2, 0),
        b('rightHand', -0.2, 0, 0),
        b('head', 0.1, 0.1, -0.1),
      ]},
      // 头微歪 + 微微点头
      { time: 0.8, poses: [
        b('rightUpperArm', 0, 0, -0.3),
        b('rightLowerArm', -1.5, -0.2, 0),
        b('rightHand', -0.2, 0, 0),
        b('head', 0.2, 0.1, -0.12),
      ]},
      { time: 1.1, poses: [
        b('rightUpperArm', 0, 0, -0.3),
        b('rightLowerArm', -1.5, -0.2, 0),
        b('rightHand', -0.2, 0, 0),
        b('head', 0.12, 0.1, -0.1),
      ]},
      { time: 1.4, poses: [
        b('rightUpperArm', 0, 0, -0.3),
        b('rightLowerArm', -1.5, -0.2, 0),
        b('rightHand', -0.2, 0, 0),
        b('head', 0.22, 0.1, -0.13),
      ]},
      { time: 1.7, poses: [
        b('rightUpperArm', 0, 0, -0.3),
        b('rightLowerArm', -1.5, -0.2, 0),
        b('rightHand', -0.2, 0, 0),
        b('head', 0.15, 0.1, -0.1),
      ]},
      { time: 2.0, poses: [
        b('rightUpperArm', 0, 0, -0.3),
        b('rightLowerArm', -1.5, -0.2, 0),
        b('rightHand', -0.2, 0, 0),
        b('head', 0.18, 0.1, -0.1),
      ]},
      // 开始放下
      { time: 2.2, poses: [
        b('rightUpperArm', 0, 0, -0.6),
        b('rightLowerArm', -0.8, -0.1, 0),
        b('head', 0.1, 0, 0),
      ]},
      { time: 2.5, poses: [] },
    ],
    expression: { name: 'relaxed', weight: 0.3 },
  },

  /** 惊讶：双臂快速张开 + 头后仰 */
  surprised: {
    name: 'surprised',
    loop: false,
    duration: 1.0,
    fadeIn: 0.08,
    fadeOut: 0.25,
    keyframes: [
      { time: 0.0, poses: [] },
      // 双臂快速张开（接近 T-pose）
      { time: 0.1, poses: [
        b('leftUpperArm', -0.2, 0, 0.6),
        b('rightUpperArm', -0.2, 0, -0.6),
        b('leftLowerArm', -0.3, 0, 0),
        b('rightLowerArm', -0.3, 0, 0),
        b('head', -0.15, 0, 0),
        b('spine', -0.05, 0, 0),
      ]},
      // 保持惊讶姿态
      { time: 0.3, poses: [
        b('leftUpperArm', -0.2, 0, 0.6),
        b('rightUpperArm', -0.2, 0, -0.6),
        b('leftLowerArm', -0.3, 0, 0),
        b('rightLowerArm', -0.3, 0, 0),
        b('head', -0.15, 0, 0),
        b('spine', -0.05, 0, 0),
      ]},
      { time: 0.6, poses: [
        b('leftUpperArm', -0.2, 0, 0.6),
        b('rightUpperArm', -0.2, 0, -0.6),
        b('leftLowerArm', -0.3, 0, 0),
        b('rightLowerArm', -0.3, 0, 0),
        b('head', -0.12, 0, 0),
      ]},
      // 开始收回
      { time: 0.8, poses: [
        b('leftUpperArm', 0, 0, 0.9),
        b('rightUpperArm', 0, 0, -0.9),
        b('leftLowerArm', -0.1, 0, 0),
        b('rightLowerArm', -0.1, 0, 0),
        b('head', -0.05, 0, 0),
      ]},
      { time: 1.0, poses: [] },
    ],
    expression: { name: 'surprised', weight: 1.0 },
  },

  /** 跳舞：身体左右摆 + 双臂交替舞动（循环 2.0s） */
  dance: {
    name: 'dance',
    loop: true,
    duration: 2.0,
    fadeIn: 0.4,
    fadeOut: 0.5,
    keyframes: [
      // 起始：双臂略抬起
      { time: 0.0, poses: [
        b('leftUpperArm', -0.3, 0, 0.7),
        b('rightUpperArm', -0.3, 0, -0.7),
        b('leftLowerArm', -0.8, 0, 0.2),
        b('rightLowerArm', -0.8, 0, -0.2),
        b('spine', 0, 0, 0),
      ]},
      // 身体左倾 + 左臂下右臂上
      { time: 0.25, poses: [
        b('leftUpperArm', -0.2, 0, 0.9),
        b('rightUpperArm', -0.4, 0, -0.4),
        b('leftLowerArm', -0.6, 0, 0.2),
        b('rightLowerArm', -1.0, 0, -0.2),
        b('spine', 0, 0, 0.12),
        b('head', 0, 0.05, 0.05),
      ]},
      // 身体回中 + 双臂交叉
      { time: 0.5, poses: [
        b('leftUpperArm', -0.4, 0, 0.5),
        b('rightUpperArm', -0.4, 0, -0.5),
        b('leftLowerArm', -1.0, 0, 0.3),
        b('rightLowerArm', -1.0, 0, -0.3),
        b('spine', 0, 0, 0),
        b('head', 0, 0, 0),
      ]},
      // 身体右倾 + 左臂上右臂下
      { time: 0.75, poses: [
        b('leftUpperArm', -0.4, 0, -0.4),
        b('rightUpperArm', -0.2, 0, -0.9),
        b('leftLowerArm', -1.0, 0, 0.2),
        b('rightLowerArm', -0.6, 0, -0.2),
        b('spine', 0, 0, -0.12),
        b('head', 0, -0.05, -0.05),
      ]},
      // 身体回中
      { time: 1.0, poses: [
        b('leftUpperArm', -0.3, 0, 0.7),
        b('rightUpperArm', -0.3, 0, -0.7),
        b('leftLowerArm', -0.8, 0, 0.2),
        b('rightLowerArm', -0.8, 0, -0.2),
        b('spine', 0, 0, 0),
      ]},
      // 身体左转 + 左倾
      { time: 1.25, poses: [
        b('leftUpperArm', -0.3, 0, 0.6),
        b('rightUpperArm', -0.5, 0, -0.5),
        b('leftLowerArm', -0.9, 0, 0.3),
        b('rightLowerArm', -0.9, 0, -0.3),
        b('spine', 0, 0.15, 0.08),
        b('head', 0, 0.1, 0.05),
      ]},
      // 身体右转 + 右倾
      { time: 1.5, poses: [
        b('leftUpperArm', -0.5, 0, 0.5),
        b('rightUpperArm', -0.3, 0, -0.6),
        b('leftLowerArm', -0.9, 0, 0.3),
        b('rightLowerArm', -0.9, 0, -0.3),
        b('spine', 0, -0.15, -0.08),
        b('head', 0, -0.1, -0.05),
      ]},
      // 身体回中
      { time: 1.75, poses: [
        b('leftUpperArm', -0.3, 0, 0.7),
        b('rightUpperArm', -0.3, 0, -0.7),
        b('leftLowerArm', -0.8, 0, 0.2),
        b('rightLowerArm', -0.8, 0, -0.2),
        b('spine', 0, 0, 0),
      ]},
      { time: 2.0, poses: [
        b('leftUpperArm', -0.3, 0, 0.7),
        b('rightUpperArm', -0.3, 0, -0.7),
        b('leftLowerArm', -0.8, 0, 0.2),
        b('rightLowerArm', -0.8, 0, -0.2),
      ]},
    ],
    expression: { name: 'happy', weight: 0.8 },
  },

  /** 坐下：腿弯曲坐姿 + 呼吸起伏（循环 2.0s） */
  sit: {
    name: 'sit',
    loop: true,
    duration: 2.0,
    fadeIn: 0.5,
    fadeOut: 0.5,
    keyframes: [
      // 坐姿基础：腿弯曲 + 身体微前倾 + 手臂放腿上
      { time: 0.0, poses: [
        b('leftUpperLeg', -1.4, 0, 0),
        b('rightUpperLeg', -1.4, 0, 0),
        b('leftLowerLeg', 1.4, 0, 0),
        b('rightLowerLeg', 1.4, 0, 0),
        b('spine', 0.15, 0, 0),
        b('leftUpperArm', 0, 0, 0.9),
        b('rightUpperArm', 0, 0, -0.9),
        b('leftLowerArm', -0.8, 0, 0),
        b('rightLowerArm', -0.8, 0, 0),
      ]},
      // 呼吸：身体微起
      { time: 0.5, poses: [
        b('leftUpperLeg', -1.4, 0, 0),
        b('rightUpperLeg', -1.4, 0, 0),
        b('leftLowerLeg', 1.4, 0, 0),
        b('rightLowerLeg', 1.4, 0, 0),
        b('spine', 0.12, 0, 0),
        b('leftUpperArm', 0, 0, 0.9),
        b('rightUpperArm', 0, 0, -0.9),
        b('leftLowerArm', -0.8, 0, 0),
        b('rightLowerArm', -0.8, 0, 0),
        b('head', -0.03, 0, 0),
      ]},
      // 呼吸：身体微落
      { time: 1.0, poses: [
        b('leftUpperLeg', -1.4, 0, 0),
        b('rightUpperLeg', -1.4, 0, 0),
        b('leftLowerLeg', 1.4, 0, 0),
        b('rightLowerLeg', 1.4, 0, 0),
        b('spine', 0.16, 0, 0),
        b('leftUpperArm', 0, 0, 0.9),
        b('rightUpperArm', 0, 0, -0.9),
        b('leftLowerArm', -0.8, 0, 0),
        b('rightLowerArm', -0.8, 0, 0),
      ]},
      // 呼吸：身体微起
      { time: 1.5, poses: [
        b('leftUpperLeg', -1.4, 0, 0),
        b('rightUpperLeg', -1.4, 0, 0),
        b('leftLowerLeg', 1.4, 0, 0),
        b('rightLowerLeg', 1.4, 0, 0),
        b('spine', 0.12, 0, 0),
        b('leftUpperArm', 0, 0, 0.9),
        b('rightUpperArm', 0, 0, -0.9),
        b('leftLowerArm', -0.8, 0, 0),
        b('rightLowerArm', -0.8, 0, 0),
        b('head', -0.03, 0, 0),
      ]},
      { time: 2.0, poses: [
        b('leftUpperLeg', -1.4, 0, 0),
        b('rightUpperLeg', -1.4, 0, 0),
        b('leftLowerLeg', 1.4, 0, 0),
        b('rightLowerLeg', 1.4, 0, 0),
        b('spine', 0.15, 0, 0),
        b('leftUpperArm', 0, 0, 0.9),
        b('rightUpperArm', 0, 0, -0.9),
        b('leftLowerArm', -0.8, 0, 0),
        b('rightLowerArm', -0.8, 0, 0),
      ]},
    ],
    expression: { name: 'relaxed', weight: 0.3 },
  },

  /** 鞠躬：身体前倾后回正 */
  bow: {
    name: 'bow',
    loop: false,
    duration: 1.5,
    fadeIn: 0.25,
    fadeOut: 0.35,
    keyframes: [
      { time: 0.0, poses: [] },
      // 身体前倾
      { time: 0.3, poses: [
        b('spine', 0.3, 0, 0),
        b('chest', 0.15, 0, 0),
        b('head', 0.1, 0, 0),
      ]},
      // 深度鞠躬
      { time: 0.5, poses: [
        b('spine', 0.6, 0, 0),
        b('chest', 0.25, 0, 0),
        b('upperChest', 0.15, 0, 0),
        b('head', 0.2, 0, 0),
        b('leftUpperArm', 0, 0, 1.4),
        b('rightUpperArm', 0, 0, -1.4),
      ]},
      // 保持鞠躬
      { time: 0.8, poses: [
        b('spine', 0.6, 0, 0),
        b('chest', 0.25, 0, 0),
        b('upperChest', 0.15, 0, 0),
        b('head', 0.2, 0, 0),
        b('leftUpperArm', 0, 0, 1.4),
        b('rightUpperArm', 0, 0, -1.4),
      ]},
      // 开始起身
      { time: 1.1, poses: [
        b('spine', 0.3, 0, 0),
        b('chest', 0.12, 0, 0),
        b('head', 0.1, 0, 0),
      ]},
      { time: 1.5, poses: [] },
    ],
    expression: { name: 'relaxed', weight: 0.5 },
  },
}

/** 动作播放器状态 */
export interface MotionPlayerState {
  current: MotionDef | null
  elapsed: number
  weight: number
  fadingOut: boolean
}

export function createMotionPlayer(): MotionPlayerState {
  return { current: null, elapsed: 0, weight: 0, fadingOut: false }
}

/** 播放动作。若当前有动作在播，立即切换。 */
export function playMotion(state: MotionPlayerState, motionName: string): boolean {
  const def = MOTION_LIBRARY[motionName]
  if (!def) {
    console.warn(`[VRM-Pose] 未知动作: ${motionName}`)
    return false
  }
  state.current = def
  state.elapsed = 0
  state.weight = 0
  state.fadingOut = false
  return true
}

/** 停止当前动作（开始 fade out） */
export function stopMotion(state: MotionPlayerState): void {
  if (state.current && !state.fadingOut) {
    state.fadingOut = true
  }
}

/**
 * 每帧更新动作播放器：计算权重、采样关键帧、应用姿态到骨骼。
 *
 * 流程：
 *  1. 先应用基础姿态（手臂下垂）—— weight=1 直接赋值
 *  2. 计算当前动作权重（fade in/hold/fade out）
 *  3. 采样关键帧得到当前时刻的目标姿态（关键帧间 cosine easing 插值）
 *  4. 按权重把骨骼从基础姿态 lerp 到目标姿态
 *  5. 应用表情
 */
export function updateMotionPlayer(
  state: MotionPlayerState,
  vrm: VRM,
  delta: number,
  _idleTime: number,
): void {
  const humanoid = vrm.humanoid
  if (!humanoid) return

  // 1. 先应用基础姿态（手臂下垂）
  applyPose(vrm, BASE_POSE, 1.0)

  // 2. 计算权重 + 采样关键帧
  if (!state.current) return
  state.elapsed += delta
  const def = state.current

  if (def.loop) {
    updateLoopMotion(state, def)
  } else {
    updateOneShotMotion(state, def)
  }

  if (state.weight <= 0) return

  // 3. 采样当前时刻的关键帧姿态
  const sampleTime = def.loop
    ? state.elapsed % def.duration
    : Math.min(state.elapsed, def.duration)
  const sampled = sampleMotion(def, sampleTime)

  // 4. 按权重叠加到骨骼（基础姿态已应用，lerp 到目标）
  applyPose(vrm, sampled, state.weight)

  // 5. 应用表情
  if (def.expression) {
    applyExpression(vrm, def.expression.name, def.expression.weight * state.weight)
  }
}

/** 更新循环动作权重 */
function updateLoopMotion(state: MotionPlayerState, def: MotionDef): void {
  if (state.fadingOut) {
    state.weight = Math.max(0, state.weight - 1 / Math.max(def.fadeOut, 0.01))
    if (state.weight <= 0) {
      state.current = null
      state.weight = 0
      state.fadingOut = false
    }
  } else {
    state.weight = Math.min(1, state.weight + 1 / Math.max(def.fadeIn, 0.01))
  }
}

/** 更新一次性动作权重（fade in → hold → fade out → 结束） */
function updateOneShotMotion(state: MotionPlayerState, def: MotionDef): void {
  const totalDur = def.duration
  const fadeOutStart = totalDur - def.fadeOut
  if (state.elapsed < def.fadeIn) {
    // fade in
    state.weight = state.elapsed / def.fadeIn
  } else if (state.elapsed < fadeOutStart) {
    // hold
    state.weight = 1.0
  } else if (state.elapsed < totalDur) {
    // fade out
    state.weight = (totalDur - state.elapsed) / def.fadeOut
  } else {
    // 结束
    state.current = null
    state.weight = 0
  }
}

/**
 * 采样动作在指定时刻的姿态。
 *
 * 在关键帧之间用 cosine easing 插值，让运动平滑自然。
 * 未列出的骨骼偏移为 0（保持基础姿态）。
 */
function sampleMotion(def: MotionDef, time: number): BoneRotation[] {
  const frames = def.keyframes
  if (frames.length === 0) return []
  if (frames.length === 1 || time <= frames[0].time) return frames[0].poses
  if (time >= frames[frames.length - 1].time) return frames[frames.length - 1].poses

  // 找到 time 所在的关键帧区间 [i, i+1]
  let i = 0
  for (let k = 0; k < frames.length - 1; k++) {
    if (time >= frames[k].time && time <= frames[k + 1].time) {
      i = k
      break
    }
  }

  const a = frames[i]
  const bFrame = frames[i + 1]
  const span = bFrame.time - a.time
  if (span <= 0) return bFrame.poses

  // 归一化进度 [0,1]
  const t = (time - a.time) / span
  // cosine easing：0→1 平滑加速再减速，比线性插值更自然
  const eased = 0.5 - 0.5 * Math.cos(t * Math.PI)

  // 收集两帧涉及的所有骨骼
  const bones = new Set<BoneName>()
  for (const p of a.poses) bones.add(p.bone)
  for (const p of bFrame.poses) bones.add(p.bone)

  const result: BoneRotation[] = []
  for (const bone of bones) {
    const ra = a.poses.find((p) => p.bone === bone)?.rotation ?? [0, 0, 0]
    const rb = bFrame.poses.find((p) => p.bone === bone)?.rotation ?? [0, 0, 0]
    result.push({
      bone,
      rotation: [
        lerp(ra[0], rb[0], eased),
        lerp(ra[1], rb[1], eased),
        lerp(ra[2], rb[2], eased),
      ],
    })
  }
  return result
}

/**
 * 应用一组骨骼旋转到 VRM 模型。
 *
 * weight=1 时直接赋值（用于基础姿态）；
 * weight<1 时从当前骨骼旋转 lerp 到目标（用于动作叠加）。
 */
function applyPose(vrm: VRM, poses: BoneRotation[], weight: number): void {
  const humanoid = vrm.humanoid
  if (!humanoid) return
  for (const p of poses) {
    const bone = humanoid.getNormalizedBoneNode(p.bone as never)
    if (!bone) continue
    if (weight >= 1) {
      bone.rotation.set(p.rotation[0], p.rotation[1], p.rotation[2])
    } else {
      bone.rotation.x = lerp(bone.rotation.x, p.rotation[0], weight)
      bone.rotation.y = lerp(bone.rotation.y, p.rotation[1], weight)
      bone.rotation.z = lerp(bone.rotation.z, p.rotation[2], weight)
    }
  }
}

/** 应用 VRM 表情 */
function applyExpression(vrm: VRM, name: string, weight: number): void {
  const expressionManager = vrm.expressionManager
  if (!expressionManager) return
  try {
    expressionManager.setValue(name, weight)
  } catch {
    // 表情名不存在时忽略
  }
}

/** 线性插值 */
function lerp(a: number, b: number, t: number): number {
  return a + (b - a) * t
}

/** 获取所有可用动作名（供前端列表展示） */
export function getAvailableMotions(): string[] {
  return Object.keys(MOTION_LIBRARY)
}
