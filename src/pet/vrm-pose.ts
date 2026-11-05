/**
 * VRM 程序化关键帧动作系统（动作层）。
 *
 * 架构定位（动作 → 引擎 → 模型）：
 *  - 动作层（本文件）：把 MotionDef 关键帧转换为统一的 VRMAnimation 对象
 *  - 引擎层（vrm-sdk.ts）：createVRMAnimationClip + AnimationMixer 统一驱动
 *  - 模型层（vrm-loader.ts）：VRM 加载、版本适配、SpringBone 初始化
 *
 * 与 vrm-fbx.ts / vrm-vrma.ts 的关系：
 *  三种动作源都输出 VRMAnimation 对象，由 vrm-sdk.ts 的 createVRMAnimationClip
 *  统一处理坐标系镜像（VRM 0.x 的 quaternion x/z 分量取反）。本文件关键帧
 *  按"+Z 朝向"定义（与 VRMA/FBX 动作数据一致），由引擎层保证方向正确。
 *
 * 坐标系（+Z 朝向，X 右 Y 上 Z 前，模型面朝 +Z 相机）：
 *  - 手臂：方向对齐法（指定目标指向自动计算旋转，避免欧拉角方向错误）
 *  - 手到脸/头：两骨 IK（armReach），给定手腕目标点 + 肘部极方向反解旋转，
 *    目标点基于实测体型档案（BodyProfile），适配高个/Q版不同比例模型
 *  - 头部/脊柱：X+: 低头/前弯；X-: 抬头/后仰；Y+: 左转；Y-: 右转；Z+: 左倾；Z-: 右倾
 *  - 腿部：upperLeg X-: 前抬（坐姿）；lowerLeg X+: 后弯
 *
 * 关键帧是"绝对旋转"（相对 T-pose 的目标姿态），不是偏移。
 * poses 支持惰性求值（() => BoneRotation[]）：IK 目标点依赖体型档案，
 * 必须在 loadVrmModel 注入实测档案后、clip 构建时才计算，因此所有用到
 * armReach/facePoint 的关键帧都写成函数形式。
 * poseMotionToVRMAnimation 直接转 quaternion 写入 VRMAnimation，
 * 未列出的骨骼用 computeIdlePose 填充，确保动作结束后回基础姿态。
 */

import * as THREE from 'three'
import { VRMAnimation } from '@pixiv/three-vrm-animation'
import type { VRM, VRMHumanBoneName, VRMExpressionPresetName } from '@pixiv/three-vrm'
import { isVRM0 } from './vrm-loader'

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

type Side = 'left' | 'right'
type Vec3Tuple = [number, number, number]
type QuatTuple = [number, number, number, number]

/** 一个骨骼的目标旋转，支持欧拉角或四元数 */
interface BoneRotation {
  bone: BoneName
  /** 欧拉角（弧度），相对 T-pose 的绝对旋转 */
  rotation?: Vec3Tuple
  /** 四元数，相对 T-pose 的绝对旋转（优先使用） */
  quaternion?: QuatTuple
}

/**
 * 关键帧的骨骼姿态：静态数组或惰性函数。
 * 惰性函数在 clip 构建时求值（此时体型档案已注入），IK 目标点才能算准。
 */
type PoseList = BoneRotation[] | (() => BoneRotation[])

/** 关键帧：某一时刻的骨骼姿态快照 */
interface MotionKeyframe {
  /** 相对动作开始的时间（秒） */
  time: number
  /** 该时刻的目标骨骼旋转（绝对旋转，未列出的骨骼保持 idle 姿态） */
  poses: PoseList
  /** 髋部Y轴偏移（米），用于跳跃、坐下等动作 */
  hipsY?: number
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
 * 待机姿态（手臂自然下垂）——方向对齐法。
 *
 * 为什么不用写死的欧拉角：
 *  旧方案 BASE_POSE 写死 upperArm Z=±1.5rad（≈86°），假定所有模型的骨骼
 *  rest 方向都是标准 T-pose 的 ±X。不同模型的骨骼轴向存在差异（尤其
 *  xiaoyu 这类 VRoid 模型），固定角度会导致手臂下垂不足（向外散开 30-45°）。
 *
 * 方向对齐法（与 rest pose 无关，T-pose / A-pose 均适用）：
 *  对每根骨骼，用 Quaternion.setFromUnitVectors(restDir, targetDir) 计算
 *  "把骨骼从 rest 方向转到目标方向"的旋转。rest 方向由 normalized bone 的
 *  T-pose 语义确定（VRM 规范保证），目标方向是期望的世界方向（向下、略外展）。
 *
 * 坐标语义：全部按 +Z 朝向定义（与 VRMA/FBX 动作数据一致）：
 *  - 左手 rest 方向 +X，右手 -X
 *  - 模型前方 = +Z
 *  VRM 0.x 模型（朝 -Z）由调用方/引擎层统一镜像（quaternion x/z 取反），
 *  与 createVRMAnimationClip 的处理完全一致。
 */

/** 上臂外展角（弧度）：0 = 完全垂直贴体，0.14 ≈ 8° 自然外展 */
const ARM_OUTWARD_ANGLE = 0.14
/** 小臂外展角（比上臂更垂直，自然垂落） */
const FOREARM_OUTWARD_ANGLE = 0.06
/** 小臂前弯角（弧度）：肘部自然微弯向前，避免完全笔直僵硬 */
const ELBOW_FORWARD_ANGLE = 0.22

/** 手臂 rest 方向（T-pose） */
const ARM_REST_DIR: Record<Side, THREE.Vector3> = {
  left: new THREE.Vector3(1, 0, 0),
  right: new THREE.Vector3(-1, 0, 0),
}

/**
 * 计算待机姿态的骨骼 quaternion 表（+Z 朝向语义）。
 *
 * 返回 Map<骨骼名, quaternion>：
 *  - quaternion 是 normalized bone 的局部旋转（相对 T-pose rest 的绝对旋转）
 *  - applyBasePose（直接 set 骨骼）和 poseMotionToVRMAnimation（clip 填充）共用，
 *    保证 idle 姿态与动作结束后的回归姿态完全一致
 */
export function computeIdlePose(): Map<BoneName, THREE.Quaternion> {
  const pose = new Map<BoneName, THREE.Quaternion>()

  // --- 上臂：rest(±X) → 目标(±sin外展, -cos外展, 0)，即下垂且略向外 ---
  const armSin = Math.sin(ARM_OUTWARD_ANGLE)
  const armCos = Math.cos(ARM_OUTWARD_ANGLE)
  const leftArmTarget = new THREE.Vector3(armSin, -armCos, 0)
  const rightArmTarget = new THREE.Vector3(-armSin, -armCos, 0)
  const leftUpperQuat = new THREE.Quaternion().setFromUnitVectors(
    new THREE.Vector3(1, 0, 0), leftArmTarget,
  )
  const rightUpperQuat = new THREE.Quaternion().setFromUnitVectors(
    new THREE.Vector3(-1, 0, 0), rightArmTarget,
  )
  pose.set('leftUpperArm', leftUpperQuat)
  pose.set('rightUpperArm', rightUpperQuat)

  // --- 小臂：在上臂基础上更垂直 + 略向前弯 ---
  // 小臂局部旋转是"相对父骨骼（上臂）"的：
  //   世界方向 = 上臂世界旋转 × 小臂局部旋转 × rest
  //   目标：世界方向 = forearmTarget
  //   → 小臂局部旋转 = setFromUnitVectors(rest, 上臂旋转⁻¹ × forearmTarget)
  const foreSin = Math.sin(FOREARM_OUTWARD_ANGLE)
  const foreCos = Math.cos(FOREARM_OUTWARD_ANGLE)
  const elbowFwd = Math.sin(ELBOW_FORWARD_ANGLE)
  const leftForeTarget = new THREE.Vector3(foreSin, -foreCos, elbowFwd).normalize()
  const rightForeTarget = new THREE.Vector3(-foreSin, -foreCos, elbowFwd).normalize()

  const leftUpperInv = leftUpperQuat.clone().invert()
  const rightUpperInv = rightUpperQuat.clone().invert()
  pose.set('leftLowerArm', new THREE.Quaternion().setFromUnitVectors(
    new THREE.Vector3(1, 0, 0),
    leftForeTarget.clone().applyQuaternion(leftUpperInv),
  ))
  pose.set('rightLowerArm', new THREE.Quaternion().setFromUnitVectors(
    new THREE.Vector3(-1, 0, 0),
    rightForeTarget.clone().applyQuaternion(rightUpperInv),
  ))

  // 手部不设置：保持 rest 自然姿态
  return pose
}

/**
 * 把待机姿态（手臂下垂）直接应用到 VRM 骨骼。
 *
 * 用于 idle 状态（无 clip 播放时），避免模型显示 T-pose 双臂平举。
 * 调用时机（由引擎层 vrm-sdk.ts 调用）：
 *  - loadVrm 后（初始状态，必须在 resetSpringBone 之前）
 *  - updateIdleAnimation 每帧（无动作时，覆盖 mixer 残留）
 *  - clip fade out 完成后（resetNormalizedPose 回 T-pose，再 applyBasePose 回下垂）
 *
 * 版本适配：
 *  - computeIdlePose 按 +Z 朝向定义（与动作数据一致）
 *  - VRM 0.x 模型骨骼朝 -Z，直接 set 骨骼绕过了 clip 管线，
 *    需手动做与 createVRMAnimationClip 等价的镜像（quaternion x/z 取反）
 *  - VRM 1.0 模型骨骼已朝 +Z，直接 set 原值
 *
 * @param vrm 目标 VRM 模型
 */
export function applyBasePose(vrm: VRM): void {
  const humanoid = vrm.humanoid
  if (!humanoid) return
  const mirror = isVRM0(vrm) // VRM 0.x 需镜像（与 clip 管线的 x/z 取反等价）
  for (const [boneName, q] of computeIdlePose()) {
    const bone = humanoid.getNormalizedBoneNode(boneName as never)
    if (!bone) continue
    if (mirror) {
      bone.quaternion.set(-q.x, q.y, -q.z, q.w)
    } else {
      bone.quaternion.copy(q)
    }
  }
}

// =====================================================================
//  方向对齐法辅助函数（解决动作方向反转问题）
// =====================================================================

/** 方向构造器：用身体语义描述目标指向（自动归一化） */
function D(side: Side, out: number, up: number, fwd: number): Vec3Tuple {
  const v = new THREE.Vector3(side === 'left' ? out : -out, up, fwd).normalize()
  return [v.x, v.y, v.z]
}

/** 方向对齐法反解手臂两节骨骼旋转 */
function armQuats(
  side: Side,
  upperDir: Vec3Tuple,
  foreDir: Vec3Tuple,
): { upper: THREE.Quaternion; lower: THREE.Quaternion } {
  const rest = ARM_REST_DIR[side]
  const upper = new THREE.Quaternion().setFromUnitVectors(
    rest,
    new THREE.Vector3(...upperDir).normalize(),
  )
  const foreLocal = new THREE.Vector3(...foreDir)
    .normalize()
    .applyQuaternion(upper.clone().invert())
  const lower = new THREE.Quaternion().setFromUnitVectors(rest, foreLocal)
  return { upper, lower }
}

/** 手臂姿态：指定上臂指向，可选小臂指向 */
function arm(side: Side, upperDir: Vec3Tuple, foreDir?: Vec3Tuple): BoneRotation[] {
  const { upper, lower } = armQuats(side, upperDir, foreDir ?? upperDir)
  const upperBone: BoneName = side === 'left' ? 'leftUpperArm' : 'rightUpperArm'
  const lowerBone: BoneName = side === 'left' ? 'leftLowerArm' : 'rightLowerArm'
  return [
    { bone: upperBone, quaternion: upper.toArray() as QuatTuple },
    { bone: lowerBone, quaternion: lower.toArray() as QuatTuple },
  ]
}

/** 叉腰姿势 */
function handOnHip(side: Side): BoneRotation[] {
  const upperDir = D(side, 0.3, -0.6, 0.2)
  const foreDir = D(side, 0.6, -0.3, 0.7)
  return arm(side, upperDir, foreDir)
}

/** 头部姿势 */
function head(x: number, y: number, z: number): BoneRotation[] {
  return [{ bone: 'head', rotation: [x, y, z] }]
}

/** 颈部姿势 */
function neck(x: number, y: number, z: number): BoneRotation[] {
  return [{ bone: 'neck', rotation: [x, y, z] }]
}

/** 脊柱姿势 */
function spine(x: number, y: number, z: number): BoneRotation[] {
  return [{ bone: 'spine', rotation: [x, y, z] }]
}

/** 胸部姿势 */
function chest(x: number, y: number, z: number): BoneRotation[] {
  return [{ bone: 'chest', rotation: [x, y, z] }]
}

/** 上胸部姿势 */
function upperChest(x: number, y: number, z: number): BoneRotation[] {
  return [{ bone: 'upperChest', rotation: [x, y, z] }]
}

/** 腿部姿势 */
function leg(side: Side, upperX: number, lowerX: number): BoneRotation[] {
  const upperBone: BoneName = side === 'left' ? 'leftUpperLeg' : 'rightUpperLeg'
  const lowerBone: BoneName = side === 'left' ? 'leftLowerLeg' : 'rightLowerLeg'
  return [
    { bone: upperBone, rotation: [upperX, 0, 0] },
    { bone: lowerBone, rotation: [lowerX, 0, 0] },
  ]
}

// =====================================================================
//  体型档案（BodyProfile）+ 两骨 IK（手精确到脸/头）
// =====================================================================

/**
 * 体型档案：实测模型的肩位置、臂长、头部尺寸。
 *
 * 为什么需要：托腮/擦汗/捂脸等动作要求手腕精确到达头部附近。
 * 纯方向对齐法只能控制骨骼朝向，够不到脸（手在脸旁悬空或穿模）。
 * 两骨 IK 需要"肩在哪、臂多长、头在哪"的真实数据：
 *  不同模型比例差异巨大（1.6m 高个 vs 0.9m Q版），写死坐标必然失效。
 *
 * 测量时机：loadVrmModel 加载后、applyBasePose 之前（骨骼处于 T-pose）。
 * 坐标帧：骨骼世界坐标（VRM 0.x 经 rotateVRM0 旋转后同样面朝 +Z），
 * 与动作数据的 +Z 语义一致。
 */
export interface BodyProfile {
  /** 肩关节（upperArm 根）世界位置 */
  shoulder: Record<Side, THREE.Vector3>
  /** 上臂长度（肩→肘） */
  upperLen: Record<Side, number>
  /** 小臂长度（肘→腕） */
  foreLen: Record<Side, number>
  /** 头部骨骼世界位置（脸部目标点基准） */
  head: THREE.Vector3
  /** 脸前向距离（头骨→脸面，≈头半径） */
  faceFwd: number
  /** 脸半宽（擦拭/捂眼的横向尺度） */
  faceHalfWidth: number
  /** 脸高（下巴→头顶，托腮/捂嘴的纵向尺度） */
  faceHeight: number
}

/** 默认体型（1.55m 人类比例），未注入实测档案时的兜底 */
const DEFAULT_PROFILE: BodyProfile = {
  shoulder: {
    left: new THREE.Vector3(0.16, 1.38, 0),
    right: new THREE.Vector3(-0.16, 1.38, 0),
  },
  upperLen: { left: 0.27, right: 0.27 },
  foreLen: { left: 0.26, right: 0.26 },
  head: new THREE.Vector3(0, 1.5, 0),
  faceFwd: 0.1,
  faceHalfWidth: 0.08,
  faceHeight: 0.22,
}

/** 当前生效的体型档案（模块级单例，loadVrmModel 时注入实测值） */
let bodyProfile: BodyProfile = DEFAULT_PROFILE

/** 注入体型档案（null 恢复默认）。由 vrm-sdk.ts 在 loadVrmModel 时调用 */
export function setBodyProfile(p: BodyProfile | null): void {
  bodyProfile = p ?? DEFAULT_PROFILE
}

/**
 * 实测 VRM 模型体型档案。
 *
 * 读取 normalized bone 的世界位置（T-pose 绑定姿态）：
 *  - upperArm/lowerArm/hand 根位置 → 肩位置 + 上臂长 + 小臂长
 *  - head/neck 位置 → 头部基准 + 脸部尺度（脸宽/脸高按头颈距比例估算）
 *
 * 调用前提：骨骼处于 T-pose（applyBasePose 之前），
 * 且已刷新世界矩阵（函数内部会调用 updateMatrixWorld）。
 *
 * @returns 实测档案；骨骼缺失（非人形/异常模型）时返回 null（保持默认）
 */
export function measureBodyProfile(vrm: VRM): BodyProfile | null {
  const humanoid = vrm.humanoid
  if (!humanoid) return null
  const get = (name: string): THREE.Object3D | null =>
    humanoid.getNormalizedBoneNode(name as never) as THREE.Object3D | null
  const lUpper = get('leftUpperArm')
  const lLower = get('leftLowerArm')
  const lHand = get('leftHand')
  const rUpper = get('rightUpperArm')
  const rLower = get('rightLowerArm')
  const rHand = get('rightHand')
  const headBone = get('head')
  if (!lUpper || !lLower || !lHand || !rUpper || !rLower || !rHand || !headBone) {
    return null
  }
  const neckBone = get('neck')

  vrm.scene.updateMatrixWorld(true)
  const pos = (o: THREE.Object3D) => o.getWorldPosition(new THREE.Vector3())

  const lS = pos(lUpper)
  const lE = pos(lLower)
  const lW = pos(lHand)
  const rS = pos(rUpper)
  const rE = pos(rLower)
  const rW = pos(rHand)
  const headPos = pos(headBone)
  const neckPos = neckBone
    ? pos(neckBone)
    : headPos.clone().add(new THREE.Vector3(0, -0.14, 0))

  // 头颈距 → 头部尺度估算（头高 ≈ 2× 头颈距，脸宽/脸深按头高比例）
  const neckToHead = Math.max(headPos.distanceTo(neckPos), 0.05)
  const headSize = THREE.MathUtils.clamp(neckToHead * 2.0, 0.14, 0.5)

  return {
    shoulder: { left: lS, right: rS },
    upperLen: { left: lS.distanceTo(lE), right: rS.distanceTo(rE) },
    foreLen: { left: lE.distanceTo(lW), right: rE.distanceTo(rW) },
    head: headPos,
    faceFwd: headSize * 0.42,
    faceHalfWidth: headSize * 0.34,
    faceHeight: headSize,
  }
}

// ---------------------------------------------------------------------
//  脸部/头部目标点（基于体型档案，+Z 语义；惰性关键帧内调用）
// ---------------------------------------------------------------------

/** 额头擦拭轨迹点：t ∈ [-1, 1]，+1 = 模型右额角，-1 = 左额角 */
function foreheadPoint(t: number): THREE.Vector3 {
  const p = bodyProfile
  return new THREE.Vector3(
    // +Z 帧中模型右侧在 -X，故 t 取反
    p.head.x - t * p.faceHalfWidth,
    p.head.y + p.faceHeight * 0.3,
    p.head.z + p.faceFwd,
  )
}

/** 捂脸点（害羞/捂脸）：掌心贴面颊中部；part ∈ [0,1] 指缝张开程度（手向外挪） */
function coverFacePoint(side: Side, part = 0): THREE.Vector3 {
  const p = bodyProfile
  const sx = side === 'left' ? 1 : -1
  return new THREE.Vector3(
    p.head.x + sx * p.faceHalfWidth * (0.42 + part * 0.55),
    p.head.y - p.faceHeight * 0.02,
    p.head.z + p.faceFwd * (0.98 + part * 0.12),
  )
}

/** 托腮/托下巴点：掌根垫在下巴略偏右处 */
function chinPoint(): THREE.Vector3 {
  const p = bodyProfile
  return new THREE.Vector3(
    p.head.x - p.faceHalfWidth * 0.2,
    p.head.y - p.faceHeight * 0.5,
    p.head.z + p.faceFwd * 0.78,
  )
}

/** 捂嘴点（打哈欠/惊讶捂嘴） */
function mouthPoint(): THREE.Vector3 {
  const p = bodyProfile
  return new THREE.Vector3(
    p.head.x,
    p.head.y - p.faceHeight * 0.2,
    p.head.z + p.faceFwd * 0.95,
  )
}

/** 捂眼点（偷看）：掌心盖住眼睛 */
function eyePoint(side: Side): THREE.Vector3 {
  const p = bodyProfile
  const sx = side === 'left' ? 1 : -1
  return new THREE.Vector3(
    p.head.x + sx * p.faceHalfWidth * 0.45,
    p.head.y + p.faceHeight * 0.06,
    p.head.z + p.faceFwd,
  )
}

/** 头侧点（挠头）：耳上方头侧 */
function headSidePoint(side: Side): THREE.Vector3 {
  const p = bodyProfile
  const sx = side === 'left' ? 1 : -1
  return new THREE.Vector3(
    p.head.x + sx * p.faceHalfWidth * 1.05,
    p.head.y + p.faceHeight * 0.42,
    p.head.z + p.faceFwd * 0.15,
  )
}

// ---------------------------------------------------------------------
//  肘部极方向（pole）预设：决定肘弯朝哪边甩
// ---------------------------------------------------------------------

/** 触脸动作通用 pole：肘向外、向下、略向后（自然的抬手摸脸姿势） */
function poleFace(side: Side): Vec3Tuple {
  return [side === 'left' ? 0.9 : -0.9, -0.45, -0.2]
}

/** 双手捂脸 pole：肘更向外张（两手在脸前不打架） */
function poleCover(side: Side): Vec3Tuple {
  return [side === 'left' ? 1 : -1, -0.6, -0.1]
}

/**
 * 两骨 IK：给定手腕目标点 + 肘部极方向，反解上臂/小臂骨骼旋转。
 *
 * 原理：
 *  1. 肩 S → 目标 T 的距离 d 钳制到可达范围（略小于臂展，肘保持微弯）
 *  2. 余弦定理求肩角 α（上臂与 S→T 连线的夹角）
 *  3. pole 投影到垂直 S→T 的平面 → 肘部弯折方向 bend
 *  4. 上臂方向 = dir·cosα + bend·sinα；肘位置 = S + upperDir·a
 *  5. 小臂方向 = (T - elbow).normalize()
 *  6. 两方向送入方向对齐法 arm() 得到骨骼旋转
 *
 * 与方向对齐法的关系：arm() 解决"朝向对但够不到"，本函数解决"精确到达"。
 */
function armReach(side: Side, target: THREE.Vector3, pole: Vec3Tuple): BoneRotation[] {
  const p = bodyProfile
  const S = p.shoulder[side]
  const a = p.upperLen[side]
  const b = p.foreLen[side]
  const toTarget = target.clone().sub(S)
  // 目标距离钳制到可达范围（略小于臂展，避免肘完全伸直锁死）
  const minD = Math.abs(a - b) * 1.02 + 1e-4
  const maxD = (a + b) * 0.98
  const d = Math.min(Math.max(toTarget.length(), minD), maxD)
  const dir = toTarget.normalize()

  // 肩角（余弦定理）
  const cosAlpha = (a * a + d * d - b * b) / (2 * a * d)
  const alpha = Math.acos(Math.min(Math.max(cosAlpha, -1), 1))

  // pole 投影到垂直 dir 的平面 → 弯折方向（肘部甩向哪边）
  const poleVec = new THREE.Vector3(...pole)
  const bend = poleVec.sub(dir.clone().multiplyScalar(poleVec.dot(dir)))
  if (bend.lengthSq() < 1e-6) {
    // pole 与目标方向共线兜底：肘朝外下弯
    bend.set(side === 'left' ? 1 : -1, -0.5, 0)
  }
  bend.normalize()

  const upperDir = dir.clone().multiplyScalar(Math.cos(alpha))
    .add(bend.clone().multiplyScalar(Math.sin(alpha)))
    .normalize()
  const elbow = S.clone().add(upperDir.clone().multiplyScalar(a))
  // 用钳制后的有效目标点算小臂指向（与 upperDir 几何自洽）
  const effTarget = S.clone().add(dir.clone().multiplyScalar(d))
  const foreDir = effTarget.sub(elbow).normalize()
  return arm(side, upperDir.toArray() as Vec3Tuple, foreDir.toArray() as Vec3Tuple)
}

/**
 * 预定义动作库（关键帧驱动，绝对旋转）。共 29 个动作：
 *  - 一次性：wave/nod/shakehead/happy/shy/thinking/surprised/bow
 *            wipe_sweat/yawn/idea/angry/cheer/clap/stretch/peek/jump
 *  - 循环：  dance/sit/run/shelter/shiver/sleepy
 *  - 待机：  idle_look_around/idle_shift_weight/idle_scratch_head
 *            idle_shoulder_roll/idle_sigh/idle_foot_tap（仅调度器内部随机播放）
 *
 * 每个动作的关键帧按 +Z 朝向的直觉定义（模型面朝 +Z 相机）。
 * 手臂动作用方向对齐法（arm/D/handOnHip），头/脊柱/腿用欧拉角。
 * 关键帧未列出的骨骼保持 idle 姿态（手臂下垂）。
 */
export const MOTION_LIBRARY: Record<string, MotionDef> = {
  /** 挥手：右臂高举挥动 4 次，手腕跟随摆动，头微倾，收尾停留再放下 */
  wave: {
    name: 'wave',
    loop: false,
    duration: 3.0,
    fadeIn: 0.25,
    fadeOut: 0.35,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.35, poses: [
        ...arm('right', D('right', 0.8, 0.6, 0.2), D('right', 0.2, 0.9, 0.4)),
        ...head(0, 0, 0.06),
        ...spine(0, 0, -0.03),
      ]},
      { time: 0.62, poses: [
        ...arm('right', D('right', 0.8, 0.6, 0.2), D('right', 0.5, 0.7, 0.5)),
        ...head(0, 0, 0.09),
        ...spine(0, 0, -0.03),
      ]},
      { time: 0.9, poses: [
        ...arm('right', D('right', 0.8, 0.6, 0.2), D('right', -0.1, 0.8, 0.6)),
        ...head(0, 0, 0.05),
        ...spine(0, 0, -0.03),
      ]},
      { time: 1.18, poses: [
        ...arm('right', D('right', 0.8, 0.6, 0.2), D('right', 0.5, 0.7, 0.5)),
        ...head(0, 0, 0.09),
        ...spine(0, 0, -0.03),
      ]},
      { time: 1.46, poses: [
        ...arm('right', D('right', 0.8, 0.6, 0.2), D('right', -0.1, 0.8, 0.6)),
        ...head(0, 0, 0.05),
        ...spine(0, 0, -0.03),
      ]},
      { time: 1.74, poses: [
        ...arm('right', D('right', 0.8, 0.6, 0.2), D('right', 0.5, 0.7, 0.5)),
        ...head(0, 0, 0.09),
        ...spine(0, 0, -0.03),
      ]},
      // 挥完停留（微笑看着对方）
      { time: 2.05, poses: [
        ...arm('right', D('right', 0.8, 0.62, 0.2), D('right', 0.3, 0.85, 0.45)),
        ...head(0, 0, 0.08),
        ...spine(0, 0, -0.02),
      ]},
      { time: 2.45, poses: [
        ...arm('right', D('right', 0.55, 0.35, 0.25), D('right', 0.25, 0.55, 0.35)),
        ...head(0, 0, 0.04),
      ]},
      { time: 2.75, poses: [
        ...arm('right', D('right', 0.3, -0.1, 0.12), D('right', 0.12, 0.15, 0.22)),
      ]},
      { time: 3.0, poses: [] },
    ],
    expression: { name: 'happy', weight: 0.8 },
  },

  /** 点头：头部点 3 次（深→中→轻）收尾回正，颈部和胸口跟随 */
  nod: {
    name: 'nod',
    loop: false,
    duration: 1.6,
    fadeIn: 0.15,
    fadeOut: 0.25,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.22, poses: [...head(0.42, 0, 0), ...neck(0.18, 0, 0), ...chest(0.05, 0, 0)] },
      { time: 0.42, poses: [...head(-0.08, 0, 0), ...neck(-0.03, 0, 0)] },
      { time: 0.64, poses: [...head(0.36, 0, 0), ...neck(0.15, 0, 0), ...chest(0.04, 0, 0)] },
      { time: 0.84, poses: [...head(-0.05, 0, 0)] },
      { time: 1.05, poses: [...head(0.18, 0, 0), ...neck(0.07, 0, 0)] },
      { time: 1.3, poses: [...head(-0.02, 0, 0)] },
      { time: 1.6, poses: [] },
    ],
    expression: { name: 'relaxed', weight: 0.4 },
  },

  /** 摇头：左右摇 3 次幅度递减，收尾回中 */
  shakehead: {
    name: 'shakehead',
    loop: false,
    duration: 1.8,
    fadeIn: 0.15,
    fadeOut: 0.25,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.2, poses: [...head(0, 0.52, 0), ...neck(0, 0.17, 0)] },
      { time: 0.42, poses: [...head(0, -0.52, 0), ...neck(0, -0.17, 0)] },
      { time: 0.64, poses: [...head(0, 0.44, 0), ...neck(0, 0.14, 0)] },
      { time: 0.86, poses: [...head(0, -0.44, 0), ...neck(0, -0.14, 0)] },
      { time: 1.08, poses: [...head(0, 0.26, 0), ...neck(0, 0.08, 0)] },
      { time: 1.3, poses: [...head(0, -0.14, 0), ...neck(0, -0.04, 0)] },
      { time: 1.55, poses: [...head(0, 0.04, 0)] },
      { time: 1.8, poses: [] },
    ],
    expression: { name: 'sad', weight: 0.3 },
  },

  /** 高兴：双臂上举小跳 2 次 + 张臂亮相左右摇摆，脊柱弹跳 */
  happy: {
    name: 'happy',
    loop: false,
    duration: 2.4,
    fadeIn: 0.2,
    fadeOut: 0.35,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.25, poses: [
        ...arm('left', D('left', 0.5, 0.5, 0.2), D('left', 0.3, 0.4, 0.3)),
        ...arm('right', D('right', 0.5, 0.5, 0.2), D('right', 0.3, 0.4, 0.3)),
        ...spine(0.08, 0, 0),
      ]},
      { time: 0.5, poses: [
        ...arm('left', D('left', 0.7, 0.7, 0.1), D('left', 0.5, 0.6, 0.2)),
        ...arm('right', D('right', 0.7, 0.7, 0.1), D('right', 0.5, 0.6, 0.2)),
        ...spine(-0.08, 0, 0),
        ...head(-0.1, 0, 0),
      ], hipsY: 0.06 },
      { time: 0.75, poses: [
        ...arm('left', D('left', 0.4, 0.4, 0.2), D('left', 0.2, 0.3, 0.3)),
        ...arm('right', D('right', 0.4, 0.4, 0.2), D('right', 0.2, 0.3, 0.3)),
        ...spine(0.1, 0, 0),
      ]},
      { time: 1.0, poses: [
        ...arm('left', D('left', 0.65, 0.65, 0.1), D('left', 0.45, 0.55, 0.2)),
        ...arm('right', D('right', 0.65, 0.65, 0.1), D('right', 0.45, 0.55, 0.2)),
        ...spine(-0.07, 0, 0),
        ...head(-0.09, 0, 0),
      ], hipsY: 0.06 },
      { time: 1.25, poses: [
        ...arm('left', D('left', 0.4, 0.4, 0.2), D('left', 0.2, 0.3, 0.3)),
        ...arm('right', D('right', 0.4, 0.4, 0.2), D('right', 0.2, 0.3, 0.3)),
        ...spine(0.08, 0, 0),
      ]},
      // 张臂亮相，左右各倾一次
      { time: 1.6, poses: [
        ...arm('left', D('left', 0.65, 0.5, 0.15), D('left', 0.35, 0.4, 0.25)),
        ...arm('right', D('right', 0.65, 0.5, 0.15), D('right', 0.35, 0.4, 0.25)),
        ...spine(0, 0, 0.07),
        ...head(0, 0, 0.09),
      ]},
      { time: 1.9, poses: [
        ...arm('left', D('left', 0.65, 0.5, 0.15), D('left', 0.35, 0.4, 0.25)),
        ...arm('right', D('right', 0.65, 0.5, 0.15), D('right', 0.35, 0.4, 0.25)),
        ...spine(0, 0, -0.07),
        ...head(0, 0, -0.09),
      ]},
      { time: 2.15, poses: [
        ...arm('left', D('left', 0.35, 0.2, 0.12), D('left', 0.12, 0.2, 0.22)),
        ...arm('right', D('right', 0.35, 0.2, 0.12), D('right', 0.12, 0.2, 0.22)),
        ...head(0, 0, 0.03),
      ]},
      { time: 2.4, poses: [] },
    ],
    expression: { name: 'happy', weight: 1.0 },
  },

  /** 害羞：双手捂脸（IK 贴面颊），头低左右晃，中途指缝张开偷看一眼再捂紧 */
  shy: {
    name: 'shy',
    loop: false,
    duration: 3.6,
    fadeIn: 0.3,
    fadeOut: 0.45,
    keyframes: [
      { time: 0.0, poses: [] },
      // 抬手捂住脸
      { time: 0.5, poses: () => [
        ...armReach('left', coverFacePoint('left'), poleCover('left')),
        ...armReach('right', coverFacePoint('right'), poleCover('right')),
        ...head(0.2, 0, 0),
        ...spine(0, 0.12, 0),
      ]},
      // 捂住左右轻晃
      { time: 0.95, poses: () => [
        ...armReach('left', coverFacePoint('left'), poleCover('left')),
        ...armReach('right', coverFacePoint('right'), poleCover('right')),
        ...head(0.23, 0, -0.12),
        ...spine(0, 0.1, 0),
      ]},
      { time: 1.4, poses: () => [
        ...armReach('left', coverFacePoint('left'), poleCover('left')),
        ...armReach('right', coverFacePoint('right'), poleCover('right')),
        ...head(0.21, 0, 0.12),
        ...spine(0, 0.13, 0),
      ]},
      // 指缝张开偷看（手向外挪开一点，抬头看一眼）
      { time: 1.85, poses: () => [
        ...armReach('left', coverFacePoint('left', 1), poleCover('left')),
        ...armReach('right', coverFacePoint('right', 1), poleCover('right')),
        ...head(0.02, -0.2, 0),
        ...spine(0, 0.08, 0),
      ]},
      // 赶紧再捂紧
      { time: 2.3, poses: () => [
        ...armReach('left', coverFacePoint('left'), poleCover('left')),
        ...armReach('right', coverFacePoint('right'), poleCover('right')),
        ...head(0.24, 0, 0),
        ...spine(0, 0.14, 0),
      ]},
      { time: 2.75, poses: () => [
        ...armReach('left', coverFacePoint('left'), poleCover('left')),
        ...armReach('right', coverFacePoint('right'), poleCover('right')),
        ...head(0.22, 0, -0.06),
        ...spine(0, 0.12, 0),
      ]},
      // 放下手（收到胸前再垂下）
      { time: 3.15, poses: [
        ...arm('left', D('left', 0.45, 0.05, 0.3), D('left', 0.15, 0.15, 0.55)),
        ...arm('right', D('right', 0.45, 0.05, 0.3), D('right', 0.15, 0.15, 0.55)),
        ...head(0.1, 0, 0),
      ]},
      { time: 3.6, poses: [] },
    ],
    expression: { name: 'happy', weight: 0.5 },
  },

  /** 思考：右手托下巴（IK 贴下巴），头歪斜后抬眼望左上，沉思中轻点 2 下头 */
  thinking: {
    name: 'thinking',
    loop: false,
    duration: 3.6,
    fadeIn: 0.3,
    fadeOut: 0.4,
    keyframes: [
      { time: 0.0, poses: [] },
      // 掌根垫到下巴下，头微歪
      { time: 0.5, poses: () => [
        ...armReach('right', chinPoint(), poleFace('right')),
        ...head(0.12, 0.1, -0.1),
      ]},
      // 沉思加深：头更低更歪
      { time: 0.95, poses: () => [
        ...armReach('right', chinPoint(), poleFace('right')),
        ...head(0.22, 0.1, -0.13),
        ...spine(0.04, 0, 0),
      ]},
      // 抬眼望向左上（灵光闪现前的走神）
      { time: 1.4, poses: () => [
        ...armReach('right', chinPoint(), poleFace('right')),
        ...head(-0.08, 0.25, -0.1),
        ...spine(0.02, 0, 0),
      ]},
      // 若有所思轻点头 2 下
      { time: 1.8, poses: () => [
        ...armReach('right', chinPoint(), poleFace('right')),
        ...head(-0.02, 0.25, -0.1),
      ]},
      { time: 1.95, poses: () => [
        ...armReach('right', chinPoint(), poleFace('right')),
        ...head(-0.1, 0.25, -0.1),
      ]},
      { time: 2.15, poses: () => [
        ...armReach('right', chinPoint(), poleFace('right')),
        ...head(-0.02, 0.22, -0.1),
      ]},
      // 回到歪斜沉思
      { time: 2.5, poses: () => [
        ...armReach('right', chinPoint(), poleFace('right')),
        ...head(0.15, 0.05, -0.08),
      ]},
      // 手放下收至胸前
      { time: 2.95, poses: [
        ...arm('right', D('right', 0.5, 0.2, 0.2), D('right', 0.2, 0.3, 0.4)),
        ...head(0.08, 0, 0),
      ]},
      { time: 3.3, poses: [
        ...arm('right', D('right', 0.3, -0.1, 0.12), D('right', 0.12, 0.12, 0.25)),
        ...head(0.03, 0, 0),
      ]},
      { time: 3.6, poses: [] },
    ],
    expression: { name: 'relaxed', weight: 0.3 },
  },

  /** 惊讶：双臂快速张开 + 身体后仰颤抖，双手收到胸前 */
  surprised: {
    name: 'surprised',
    loop: false,
    duration: 1.4,
    fadeIn: 0.08,
    fadeOut: 0.3,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.12, poses: [
        ...arm('left', D('left', 0.8, 0.3, 0.2), D('left', 0.6, 0.2, 0.3)),
        ...arm('right', D('right', 0.8, 0.3, 0.2), D('right', 0.6, 0.2, 0.3)),
        ...head(-0.2, 0, 0),
        ...spine(-0.08, 0, 0),
        ...leg('left', -0.15, 0.2),
      ]},
      { time: 0.35, poses: [
        ...arm('left', D('left', 0.8, 0.3, 0.2), D('left', 0.6, 0.2, 0.3)),
        ...arm('right', D('right', 0.8, 0.3, 0.2), D('right', 0.6, 0.2, 0.3)),
        ...head(-0.2, 0, 0),
        ...spine(-0.08, 0, 0),
      ]},
      { time: 0.5, poses: [
        ...arm('left', D('left', 0.75, 0.35, 0.2), D('left', 0.55, 0.25, 0.3)),
        ...arm('right', D('right', 0.75, 0.35, 0.2), D('right', 0.55, 0.25, 0.3)),
        ...head(-0.18, 0, 0),
        ...spine(-0.08, 0, 0),
      ]},
      { time: 0.65, poses: [
        ...arm('left', D('left', 0.8, 0.3, 0.2), D('left', 0.6, 0.2, 0.3)),
        ...arm('right', D('right', 0.8, 0.3, 0.2), D('right', 0.6, 0.2, 0.3)),
        ...head(-0.19, 0, 0),
        ...spine(-0.07, 0, 0),
      ]},
      { time: 0.9, poses: [
        ...arm('left', D('left', 0.4, 0.2, 0.4), D('left', 0.2, 0.3, 0.6)),
        ...arm('right', D('right', 0.4, 0.2, 0.4), D('right', 0.2, 0.3, 0.6)),
        ...head(-0.08, 0, 0),
      ]},
      { time: 1.15, poses: [
        ...arm('left', D('left', 0.2, 0.1, 0.2), D('left', 0.1, 0.2, 0.3)),
        ...arm('right', D('right', 0.2, 0.1, 0.2), D('right', 0.1, 0.2, 0.3)),
        ...head(-0.03, 0, 0),
      ]},
      { time: 1.4, poses: [] },
    ],
    expression: { name: 'surprised', weight: 1.0 },
  },

  /** 跳舞：身体左右摆 + 双臂交替舞动 + 膝盖弹跳（循环 2.4s） */
  dance: {
    name: 'dance',
    loop: true,
    duration: 2.4,
    fadeIn: 0.4,
    fadeOut: 0.5,
    keyframes: [
      { time: 0.0, poses: [
        ...arm('left', D('left', 0.5, 0.4, 0.2), D('left', 0.3, 0.3, 0.4)),
        ...arm('right', D('right', 0.5, 0.4, 0.2), D('right', 0.3, 0.3, 0.4)),
        ...spine(0, 0, 0),
      ]},
      { time: 0.3, poses: [
        ...arm('left', D('left', 0.6, 0.5, 0.15), D('left', 0.4, 0.4, 0.3)),
        ...arm('right', D('right', 0.3, 0.3, 0.25), D('right', 0.1, 0.2, 0.5)),
        ...spine(0, 0, 0.14),
        ...head(0, 0.06, 0.06),
        ...leg('right', 0, 0.25),
      ]},
      { time: 0.6, poses: [
        ...arm('left', D('left', 0.4, 0.3, 0.25), D('left', 0.2, 0.2, 0.5)),
        ...arm('right', D('right', 0.4, 0.3, 0.25), D('right', 0.2, 0.2, 0.5)),
        ...spine(0, 0, 0),
        ...head(0, 0, 0),
      ]},
      { time: 0.9, poses: [
        ...arm('left', D('left', 0.3, 0.3, 0.25), D('left', 0.1, 0.2, 0.5)),
        ...arm('right', D('right', 0.6, 0.5, 0.15), D('right', 0.4, 0.4, 0.3)),
        ...spine(0, 0, -0.14),
        ...head(0, -0.06, -0.06),
        ...leg('left', 0, 0.25),
      ]},
      { time: 1.2, poses: [
        ...arm('left', D('left', 0.5, 0.4, 0.2), D('left', 0.3, 0.3, 0.4)),
        ...arm('right', D('right', 0.5, 0.4, 0.2), D('right', 0.3, 0.3, 0.4)),
        ...spine(0, 0.15, 0),
      ]},
      { time: 1.5, poses: [
        ...arm('left', D('left', 0.55, 0.45, 0.18), D('left', 0.35, 0.35, 0.35)),
        ...arm('right', D('right', 0.45, 0.35, 0.22), D('right', 0.25, 0.25, 0.45)),
        ...spine(0, 0.2, 0.1),
        ...head(0, 0.12, 0.06),
        ...leg('right', 0, 0.25),
      ]},
      { time: 1.8, poses: [
        ...arm('left', D('left', 0.45, 0.35, 0.22), D('left', 0.25, 0.25, 0.45)),
        ...arm('right', D('right', 0.55, 0.45, 0.18), D('right', 0.35, 0.35, 0.35)),
        ...spine(0, -0.2, -0.1),
        ...head(0, -0.12, -0.06),
        ...leg('left', 0, 0.25),
      ]},
      { time: 2.1, poses: [
        ...arm('left', D('left', 0.5, 0.4, 0.2), D('left', 0.3, 0.3, 0.4)),
        ...arm('right', D('right', 0.5, 0.4, 0.2), D('right', 0.3, 0.3, 0.4)),
        ...spine(0, -0.08, 0),
      ]},
      { time: 2.4, poses: [
        ...arm('left', D('left', 0.5, 0.4, 0.2), D('left', 0.3, 0.3, 0.4)),
        ...arm('right', D('right', 0.5, 0.4, 0.2), D('right', 0.3, 0.3, 0.4)),
        ...spine(0, 0, 0),
      ]},
    ],
    expression: { name: 'happy', weight: 0.8 },
  },

  /** 坐下：腿弯曲坐姿 + 呼吸起伏 + 左右张望 + 小腿轻晃（循环 3.2s） */
  sit: {
    name: 'sit',
    loop: true,
    duration: 3.2,
    fadeIn: 0.5,
    fadeOut: 0.5,
    keyframes: [
      { time: 0.0, poses: [
        ...leg('left', -1.4, 1.4),
        ...leg('right', -1.4, 1.4),
        ...spine(0.15, 0, 0),
        ...arm('left', D('left', 0.4, -0.3, 0.3), D('left', 0.2, -0.5, 0.5)),
        ...arm('right', D('right', 0.4, -0.3, 0.3), D('right', 0.2, -0.5, 0.5)),
      ], hipsY: -0.35 },
      { time: 0.8, poses: [
        ...leg('left', -1.4, 1.45),
        ...leg('right', -1.4, 1.35),
        ...spine(0.12, 0, 0),
        ...arm('left', D('left', 0.4, -0.3, 0.3), D('left', 0.2, -0.5, 0.5)),
        ...arm('right', D('right', 0.4, -0.3, 0.3), D('right', 0.2, -0.5, 0.5)),
        ...head(-0.03, 0.2, 0),
      ], hipsY: -0.35 },
      { time: 1.6, poses: [
        ...leg('left', -1.4, 1.4),
        ...leg('right', -1.4, 1.4),
        ...spine(0.17, 0, 0),
        ...arm('left', D('left', 0.4, -0.3, 0.3), D('left', 0.2, -0.5, 0.5)),
        ...arm('right', D('right', 0.4, -0.3, 0.3), D('right', 0.2, -0.5, 0.5)),
        ...head(0, 0, 0),
      ], hipsY: -0.35 },
      { time: 2.4, poses: [
        ...leg('left', -1.4, 1.35),
        ...leg('right', -1.4, 1.45),
        ...spine(0.12, 0, 0),
        ...arm('left', D('left', 0.4, -0.3, 0.3), D('left', 0.2, -0.5, 0.5)),
        ...arm('right', D('right', 0.4, -0.3, 0.3), D('right', 0.2, -0.5, 0.5)),
        ...head(-0.03, -0.2, 0),
      ], hipsY: -0.35 },
      { time: 3.2, poses: [
        ...leg('left', -1.4, 1.4),
        ...leg('right', -1.4, 1.4),
        ...spine(0.15, 0, 0),
        ...arm('left', D('left', 0.4, -0.3, 0.3), D('left', 0.2, -0.5, 0.5)),
        ...arm('right', D('right', 0.4, -0.3, 0.3), D('right', 0.2, -0.5, 0.5)),
      ], hipsY: -0.35 },
    ],
    expression: { name: 'relaxed', weight: 0.3 },
  },

  /** 鞠躬：分两段加深的前倾鞠躬，停留后缓慢起身 */
  bow: {
    name: 'bow',
    loop: false,
    duration: 1.9,
    fadeIn: 0.25,
    fadeOut: 0.35,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.35, poses: [
        ...spine(0.3, 0, 0),
        ...chest(0.15, 0, 0),
        ...head(0.12, 0, 0),
        ...arm('left', D('left', 0.2, -0.7, 0.3), D('left', 0.1, -0.8, 0.4)),
        ...arm('right', D('right', 0.2, -0.7, 0.3), D('right', 0.1, -0.8, 0.4)),
      ]},
      { time: 0.65, poses: [
        ...spine(0.7, 0, 0),
        ...chest(0.3, 0, 0),
        ...upperChest(0.15, 0, 0),
        ...head(0.25, 0, 0),
        ...arm('left', D('left', 0.25, -0.8, 0.35), D('left', 0.15, -0.85, 0.45)),
        ...arm('right', D('right', 0.25, -0.8, 0.35), D('right', 0.15, -0.85, 0.45)),
      ]},
      { time: 1.2, poses: [
        ...spine(0.7, 0, 0),
        ...chest(0.3, 0, 0),
        ...upperChest(0.15, 0, 0),
        ...head(0.25, 0, 0),
        ...arm('left', D('left', 0.25, -0.8, 0.35), D('left', 0.15, -0.85, 0.45)),
        ...arm('right', D('right', 0.25, -0.8, 0.35), D('right', 0.15, -0.85, 0.45)),
      ]},
      { time: 1.55, poses: [
        ...spine(0.25, 0, 0),
        ...chest(0.1, 0, 0),
        ...head(0.08, 0, 0),
      ]},
      { time: 1.9, poses: [] },
    ],
    expression: { name: 'relaxed', weight: 0.5 },
  },

  /** 擦汗：右手背贴额头来回抹 3 次（IK 精确贴额）→ 甩手 → 叹气放松（左手叉腰） */
  wipe_sweat: {
    name: 'wipe_sweat',
    loop: false,
    duration: 3.6,
    fadeIn: 0.2,
    fadeOut: 0.35,
    keyframes: [
      { time: 0.0, poses: [] },
      // 手背贴上右额角
      { time: 0.4, poses: () => [
        ...armReach('right', foreheadPoint(0.8), poleFace('right')),
        ...handOnHip('left'),
        ...head(0.14, 0, 0.06),
      ]},
      // 第 1 抹：右 → 过中线
      { time: 0.75, poses: () => [
        ...armReach('right', foreheadPoint(-0.15), poleFace('right')),
        ...handOnHip('left'),
        ...head(0.15, 0, 0.1),
      ]},
      // 第 2 抹：回右
      { time: 1.1, poses: () => [
        ...armReach('right', foreheadPoint(0.7), poleFace('right')),
        ...handOnHip('left'),
        ...head(0.14, 0, 0.02),
      ]},
      // 第 3 抹：右 → 近中
      { time: 1.45, poses: () => [
        ...armReach('right', foreheadPoint(0.0), poleFace('right')),
        ...handOnHip('left'),
        ...head(0.15, 0, 0.08),
      ]},
      // 手离开额头，向后上方甩汗
      { time: 1.75, poses: [
        ...arm('right', D('right', 0.62, 0.55, 0.12), D('right', 0.4, 0.6, 0.3)),
        ...handOnHip('left'),
        ...head(0.08, 0, 0),
      ]},
      { time: 2.05, poses: [
        ...arm('right', D('right', 0.8, 0.15, 0.18), D('right', 0.55, 0.35, 0.35)),
        ...handOnHip('left'),
        ...head(0.06, 0, 0),
      ]},
      // 叹气：双手垂下，胸塌头低
      { time: 2.45, poses: [
        ...arm('right', D('right', 0.15, -0.6, 0.1), D('right', 0.1, -0.5, 0.25)),
        ...arm('left', D('left', 0.15, -0.6, 0.1), D('left', 0.1, -0.5, 0.25)),
        ...head(0.2, 0, 0),
        ...spine(0.07, 0, 0),
        ...chest(0.06, 0, 0),
      ]},
      { time: 2.9, poses: [
        ...head(0.16, 0, 0),
        ...spine(0.05, 0, 0),
      ]},
      { time: 3.25, poses: [
        ...head(0.06, 0, 0),
      ]},
      { time: 3.6, poses: [] },
    ],
    expression: { name: 'relaxed', weight: 0.5 },
  },

  /** 打哈欠：右手捂嘴（IK 贴嘴部）+ 头后仰张大嘴，打完头昏沉下垂 */
  yawn: {
    name: 'yawn',
    loop: false,
    duration: 3.8,
    fadeIn: 0.3,
    fadeOut: 0.45,
    keyframes: [
      { time: 0.0, poses: [] },
      // 手抬到嘴边，头开始后仰
      { time: 0.5, poses: () => [
        ...armReach('right', mouthPoint(), poleFace('right')),
        ...head(-0.15, 0, 0.1),
        ...spine(-0.04, 0, 0),
      ]},
      // 哈欠峰值：头大幅后仰，手捂紧嘴
      { time: 0.95, poses: () => [
        ...armReach('right', mouthPoint(), poleFace('right')),
        ...head(-0.25, 0, 0.12),
        ...spine(-0.08, 0, 0),
        ...chest(-0.05, 0, 0),
      ]},
      // 峰值保持（轻微晃动，哈欠的颤抖感）
      { time: 1.4, poses: () => [
        ...armReach('right', mouthPoint(), poleFace('right')),
        ...head(-0.23, 0.03, 0.11),
        ...spine(-0.08, 0, 0),
        ...chest(-0.05, 0, 0),
      ]},
      { time: 1.8, poses: () => [
        ...armReach('right', mouthPoint(), poleFace('right')),
        ...head(-0.18, 0, 0.1),
        ...spine(-0.06, 0, 0),
      ]},
      // 哈欠结束：手离开嘴，头昏沉前倾
      { time: 2.25, poses: [
        ...arm('right', D('right', 0.35, 0.25, 0.3), D('right', 0.15, 0.35, 0.7)),
        ...head(0.2, 0, 0.04),
        ...spine(0.08, 0, 0),
      ]},
      // 昏沉：头低垂，双臂松垮
      { time: 2.75, poses: [
        ...arm('right', D('right', 0.25, 0.1, 0.2), D('right', 0.1, 0.2, 0.4)),
        ...head(0.26, 0, -0.04),
        ...spine(0.1, 0, 0),
        ...chest(0.05, 0, 0),
      ]},
      // 缓缓回神
      { time: 3.3, poses: [
        ...head(0.12, 0, 0),
        ...spine(0.04, 0, 0),
      ]},
      { time: 3.8, poses: [] },
    ],
    expression: { name: 'relaxed', weight: 0.6 },
  },

  /** 跑步：双腿交替 + 双臂对摆 + 身体前倾（循环 0.9s） */
  run: {
    name: 'run',
    loop: true,
    duration: 0.9,
    fadeIn: 0.3,
    fadeOut: 0.3,
    keyframes: [
      { time: 0.0, poses: [
        ...leg('left', -0.8, 0.3),
        ...leg('right', 0.4, 1.0),
        ...arm('left', D('left', 0.3, -0.5, 0.4), D('left', 0.2, -0.3, 0.7)),
        ...arm('right', D('right', 0.3, 0.4, -0.3), D('right', 0.2, 0.2, 0.5)),
        ...spine(0.15, 0, 0.03),
        ...head(0.05, 0, 0),
      ], hipsY: 0.03 },
      { time: 0.225, poses: [
        ...leg('left', -0.3, 0.6),
        ...leg('right', -0.1, 0.7),
        ...arm('left', D('left', 0.2, -0.3, 0.3), D('left', 0.1, -0.2, 0.6)),
        ...arm('right', D('right', 0.2, 0.3, -0.2), D('right', 0.1, 0.2, 0.4)),
        ...spine(0.13, 0, 0),
        ...head(0.03, 0, 0),
      ], hipsY: 0.06 },
      { time: 0.45, poses: [
        ...leg('left', 0.4, 1.0),
        ...leg('right', -0.8, 0.3),
        ...arm('left', D('left', 0.3, 0.4, -0.3), D('left', 0.2, 0.2, 0.5)),
        ...arm('right', D('right', 0.3, -0.5, 0.4), D('right', 0.2, -0.3, 0.7)),
        ...spine(0.15, 0, -0.03),
        ...head(0.05, 0, 0),
      ], hipsY: 0.03 },
      { time: 0.675, poses: [
        ...leg('left', -0.1, 0.7),
        ...leg('right', -0.3, 0.6),
        ...arm('left', D('left', 0.2, 0.3, -0.2), D('left', 0.1, 0.2, 0.4)),
        ...arm('right', D('right', 0.2, -0.3, 0.3), D('right', 0.1, -0.2, 0.6)),
        ...spine(0.13, 0, 0),
        ...head(0.03, 0, 0),
      ], hipsY: 0.06 },
      { time: 0.9, poses: [
        ...leg('left', -0.8, 0.3),
        ...leg('right', 0.4, 1.0),
        ...arm('left', D('left', 0.3, -0.5, 0.4), D('left', 0.2, -0.3, 0.7)),
        ...arm('right', D('right', 0.3, 0.4, -0.3), D('right', 0.2, 0.2, 0.5)),
        ...spine(0.15, 0, 0.03),
        ...head(0.05, 0, 0),
      ], hipsY: 0.03 },
    ],
    expression: { name: 'happy', weight: 0.3 },
  },

  /** 躲雨：双手举过头顶遮挡，缩身左右张望 + 小碎步（循环 2.4s） */
  shelter: {
    name: 'shelter',
    loop: true,
    duration: 2.4,
    fadeIn: 0.4,
    fadeOut: 0.4,
    keyframes: [
      { time: 0.0, poses: [
        ...arm('left', D('left', 0.3, 0.8, 0.2), D('left', 0.2, 0.7, 0.4)),
        ...arm('right', D('right', 0.3, 0.8, 0.2), D('right', 0.2, 0.7, 0.4)),
        ...spine(0.2, 0, 0),
        ...head(0.1, 0, 0),
      ], hipsY: -0.08 },
      { time: 0.4, poses: [
        ...arm('left', D('left', 0.3, 0.8, 0.2), D('left', 0.2, 0.7, 0.4)),
        ...arm('right', D('right', 0.3, 0.8, 0.2), D('right', 0.2, 0.7, 0.4)),
        ...spine(0.22, 0.3, 0),
        ...head(0.05, 0.4, 0),
        ...leg('left', 0, 0.2),
      ], hipsY: -0.08 },
      { time: 0.8, poses: [
        ...arm('left', D('left', 0.3, 0.8, 0.2), D('left', 0.2, 0.7, 0.4)),
        ...arm('right', D('right', 0.3, 0.8, 0.2), D('right', 0.2, 0.7, 0.4)),
        ...spine(0.2, 0.1, 0),
        ...head(0.08, 0.15, 0),
      ], hipsY: -0.08 },
      { time: 1.2, poses: [
        ...arm('left', D('left', 0.3, 0.8, 0.2), D('left', 0.2, 0.7, 0.4)),
        ...arm('right', D('right', 0.3, 0.8, 0.2), D('right', 0.2, 0.7, 0.4)),
        ...spine(0.2, 0, 0),
        ...head(0.12, 0, 0),
        ...leg('right', 0, 0.2),
      ], hipsY: -0.08 },
      { time: 1.6, poses: [
        ...arm('left', D('left', 0.3, 0.8, 0.2), D('left', 0.2, 0.7, 0.4)),
        ...arm('right', D('right', 0.3, 0.8, 0.2), D('right', 0.2, 0.7, 0.4)),
        ...spine(0.22, -0.3, 0),
        ...head(0.05, -0.4, 0),
        ...leg('left', 0, 0.2),
      ], hipsY: -0.08 },
      { time: 2.0, poses: [
        ...arm('left', D('left', 0.3, 0.8, 0.2), D('left', 0.2, 0.7, 0.4)),
        ...arm('right', D('right', 0.3, 0.8, 0.2), D('right', 0.2, 0.7, 0.4)),
        ...spine(0.2, -0.1, 0),
        ...head(0.08, -0.15, 0),
      ], hipsY: -0.08 },
      { time: 2.4, poses: [
        ...arm('left', D('left', 0.3, 0.8, 0.2), D('left', 0.2, 0.7, 0.4)),
        ...arm('right', D('right', 0.3, 0.8, 0.2), D('right', 0.2, 0.7, 0.4)),
        ...spine(0.2, 0, 0),
        ...head(0.1, 0, 0),
      ], hipsY: -0.08 },
    ],
    expression: { name: 'relaxed', weight: 0.3 },
  },

  /** 新点子：先托腮沉思（IK 贴下巴），突然抬头右手食指指天，左手叉腰 */
  idea: {
    name: 'idea',
    loop: false,
    duration: 2.2,
    fadeIn: 0.12,
    fadeOut: 0.3,
    keyframes: [
      { time: 0.0, poses: [] },
      // 托腮沉思
      { time: 0.4, poses: () => [
        ...armReach('right', chinPoint(), poleFace('right')),
        ...head(0.2, 0.1, -0.1),
      ]},
      // 灵光闪现：右手直指天空，左手叉腰，头扬起
      { time: 0.65, poses: [
        ...arm('right', D('right', 0.1, 0.9, 0.1), D('right', 0.05, 0.95, 0.15)),
        ...handOnHip('left'),
        ...head(-0.14, 0, 0),
        ...spine(-0.06, 0, 0),
      ]},
      // 指天保持（轻微晃动强调兴奋）
      { time: 0.95, poses: [
        ...arm('right', D('right', 0.15, 0.85, 0.12), D('right', 0.08, 0.9, 0.18)),
        ...handOnHip('left'),
        ...head(-0.1, 0, 0.06),
        ...spine(-0.04, 0, 0),
      ]},
      { time: 1.25, poses: [
        ...arm('right', D('right', 0.1, 0.9, 0.1), D('right', 0.05, 0.95, 0.15)),
        ...handOnHip('left'),
        ...head(-0.14, 0, 0),
        ...spine(-0.06, 0, 0),
      ]},
      // 收手
      { time: 1.7, poses: [
        ...arm('right', D('right', 0.3, 0.5, 0.2), D('right', 0.1, 0.6, 0.3)),
        ...arm('left', D('left', 0.25, 0.2, 0.2), D('left', 0.1, 0.3, 0.4)),
        ...head(-0.05, 0, 0),
      ]},
      { time: 2.2, poses: [] },
    ],
    expression: { name: 'happy', weight: 0.8 },
  },

  /** 生气：双拳紧握身体发抖 + 右脚跺地 + 头前倾 */
  angry: {
    name: 'angry',
    loop: false,
    duration: 2.2,
    fadeIn: 0.15,
    fadeOut: 0.3,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.3, poses: [
        ...arm('left', D('left', 0.35, 0.1, 0.2), D('left', 0.2, 0.05, 0.3)),
        ...arm('right', D('right', 0.35, 0.1, 0.2), D('right', 0.2, 0.05, 0.3)),
        ...head(0.18, 0, 0),
        ...chest(0.08, 0, 0),
      ]},
      { time: 0.5, poses: [
        ...arm('left', D('left', 0.35, 0.1, 0.2), D('left', 0.2, 0.05, 0.3)),
        ...arm('right', D('right', 0.35, 0.1, 0.2), D('right', 0.2, 0.05, 0.3)),
        ...head(0.2, 0, 0),
        ...chest(0.08, 0, 0),
        ...spine(0, 0, 0.03),
        ...leg('right', -0.45, 0.5),
      ], hipsY: 0.03 },
      { time: 0.65, poses: [
        ...arm('left', D('left', 0.35, 0.1, 0.2), D('left', 0.2, 0.05, 0.3)),
        ...arm('right', D('right', 0.35, 0.1, 0.2), D('right', 0.2, 0.05, 0.3)),
        ...head(0.22, 0, 0),
        ...chest(0.1, 0, 0),
        ...spine(0, 0, 0),
      ]},
      { time: 0.8, poses: [
        ...arm('left', D('left', 0.35, 0.1, 0.2), D('left', 0.2, 0.05, 0.3)),
        ...arm('right', D('right', 0.35, 0.1, 0.2), D('right', 0.2, 0.05, 0.3)),
        ...head(0.2, 0, 0),
        ...chest(0.08, 0, 0),
        ...spine(0, 0, -0.03),
      ]},
      { time: 0.95, poses: [
        ...arm('left', D('left', 0.35, 0.1, 0.2), D('left', 0.2, 0.05, 0.3)),
        ...arm('right', D('right', 0.35, 0.1, 0.2), D('right', 0.2, 0.05, 0.3)),
        ...head(0.21, 0, 0),
        ...chest(0.08, 0, 0),
        ...spine(0, 0, 0.03),
      ]},
      { time: 1.15, poses: [
        ...arm('left', D('left', 0.35, 0.1, 0.2), D('left', 0.2, 0.05, 0.3)),
        ...arm('right', D('right', 0.35, 0.1, 0.2), D('right', 0.2, 0.05, 0.3)),
        ...head(0.2, 0, 0),
        ...chest(0.08, 0, 0),
        ...spine(0, 0, -0.02),
        ...leg('right', -0.4, 0.45),
      ], hipsY: 0.03 },
      { time: 1.3, poses: [
        ...arm('left', D('left', 0.35, 0.1, 0.2), D('left', 0.2, 0.05, 0.3)),
        ...arm('right', D('right', 0.35, 0.1, 0.2), D('right', 0.2, 0.05, 0.3)),
        ...head(0.22, 0, 0),
        ...chest(0.1, 0, 0),
      ]},
      { time: 1.6, poses: [
        ...arm('left', D('left', 0.3, 0.08, 0.18), D('left', 0.15, 0.04, 0.28)),
        ...arm('right', D('right', 0.3, 0.08, 0.18), D('right', 0.15, 0.04, 0.28)),
        ...head(0.15, 0, 0),
      ]},
      { time: 1.9, poses: [
        ...arm('left', D('left', 0.2, 0.06, 0.15), D('left', 0.1, 0.03, 0.25)),
        ...arm('right', D('right', 0.2, 0.06, 0.15), D('right', 0.1, 0.03, 0.25)),
        ...head(0.08, 0, 0),
      ]},
      { time: 2.2, poses: [] },
    ],
    expression: { name: 'angry', weight: 0.9 },
  },

  /** 困倦：头逐渐低垂打瞌睡，惊醒抬头，又垂下去（循环 3.2s） */
  sleepy: {
    name: 'sleepy',
    loop: true,
    duration: 3.2,
    fadeIn: 0.5,
    fadeOut: 0.5,
    keyframes: [
      { time: 0.0, poses: [
        ...head(0.1, 0, 0),
        ...neck(0.05, 0, 0),
        ...spine(0.04, 0, 0),
      ]},
      { time: 0.7, poses: [
        ...head(0.35, 0, 0.05),
        ...neck(0.15, 0, 0),
        ...spine(0.1, 0, 0),
      ]},
      { time: 1.3, poses: [
        ...head(0.42, 0, 0.08),
        ...neck(0.18, 0, 0),
        ...spine(0.13, 0, 0),
      ]},
      { time: 1.45, poses: [
        ...head(-0.06, 0.12, 0),
        ...neck(-0.02, 0.05, 0),
        ...spine(0.02, 0, 0),
      ]},
      { time: 1.8, poses: [
        ...head(0.05, 0.05, 0),
        ...neck(0.02, 0, 0),
        ...spine(0.03, 0, 0),
      ]},
      { time: 2.5, poses: [
        ...head(0.38, 0, -0.06),
        ...neck(0.16, 0, 0),
        ...spine(0.12, 0, 0),
      ]},
      { time: 3.2, poses: [
        ...head(0.1, 0, 0),
        ...neck(0.05, 0, 0),
        ...spine(0.04, 0, 0),
      ]},
    ],
    expression: { name: 'relaxed', weight: 0.6 },
  },

  /** 欢呼：双臂 V 字高举跳 2 次，左右摇摆 + 右手挥拳 */
  cheer: {
    name: 'cheer',
    loop: false,
    duration: 2.0,
    fadeIn: 0.15,
    fadeOut: 0.3,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.2, poses: [
        ...arm('left', D('left', 0.6, 0.7, 0.15), D('left', 0.4, 0.6, 0.25)),
        ...arm('right', D('right', 0.6, 0.7, 0.15), D('right', 0.4, 0.6, 0.25)),
        ...spine(0.06, 0, 0),
      ], hipsY: 0.05 },
      { time: 0.4, poses: [
        ...arm('left', D('left', 0.65, 0.75, 0.1), D('left', 0.45, 0.65, 0.2)),
        ...arm('right', D('right', 0.65, 0.75, 0.1), D('right', 0.45, 0.65, 0.2)),
        ...spine(-0.06, 0, 0),
        ...head(-0.1, 0, 0),
        ...leg('left', 0, 0.2),
        ...leg('right', 0, 0.2),
      ], hipsY: 0.08 },
      { time: 0.6, poses: [
        ...arm('left', D('left', 0.6, 0.7, 0.15), D('left', 0.4, 0.6, 0.25)),
        ...arm('right', D('right', 0.6, 0.7, 0.15), D('right', 0.4, 0.6, 0.25)),
        ...spine(0.08, 0, 0),
      ], hipsY: 0.05 },
      { time: 0.85, poses: [
        ...arm('left', D('left', 0.55, 0.65, 0.18), D('left', 0.35, 0.55, 0.28)),
        ...arm('right', D('right', 0.7, 0.8, 0.08), D('right', 0.5, 0.7, 0.18)),
        ...spine(0, 0, -0.08),
        ...head(0, 0, -0.06),
      ]},
      { time: 1.1, poses: [
        ...arm('left', D('left', 0.7, 0.8, 0.08), D('left', 0.5, 0.7, 0.18)),
        ...arm('right', D('right', 0.55, 0.65, 0.18), D('right', 0.35, 0.55, 0.28)),
        ...spine(0, 0, 0.08),
        ...head(0, 0, 0.06),
      ]},
      { time: 1.4, poses: [
        ...arm('left', D('left', 0.4, 0.3, 0.2), D('left', 0.2, 0.2, 0.4)),
        ...arm('right', D('right', 0.5, 0.6, 0.15), D('right', 0.3, 0.5, 0.25)),
        ...spine(-0.04, 0, 0),
        ...head(-0.08, 0, 0),
      ]},
      { time: 1.7, poses: [
        ...arm('left', D('left', 0.3, 0.2, 0.15), D('left', 0.1, 0.15, 0.3)),
        ...arm('right', D('right', 0.35, 0.4, 0.12), D('right', 0.15, 0.3, 0.22)),
      ]},
      { time: 2.0, poses: [] },
    ],
    expression: { name: 'happy', weight: 1.0 },
  },

  /** 鼓掌：双手胸前合十拍 4 次，节奏轻快 + 头轻点 */
  clap: {
    name: 'clap',
    loop: false,
    duration: 2.6,
    fadeIn: 0.2,
    fadeOut: 0.3,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.3, poses: [
        ...arm('left', D('left', 0.4, 0.2, 0.4), D('left', 0.1, 0.3, 0.8)),
        ...arm('right', D('right', 0.4, 0.2, 0.4), D('right', 0.1, 0.3, 0.8)),
        ...head(0.05, 0, 0),
      ]},
      { time: 0.55, poses: [
        ...arm('left', D('left', 0.4, 0.2, 0.4), D('left', 0.15, 0.35, 0.75)),
        ...arm('right', D('right', 0.4, 0.2, 0.4), D('right', 0.15, 0.35, 0.75)),
      ]},
      { time: 0.75, poses: [
        ...arm('left', D('left', 0.4, 0.2, 0.4), D('left', 0.1, 0.3, 0.8)),
        ...arm('right', D('right', 0.4, 0.2, 0.4), D('right', 0.1, 0.3, 0.8)),
        ...head(0.08, 0, 0),
      ]},
      { time: 0.95, poses: [
        ...arm('left', D('left', 0.4, 0.2, 0.4), D('left', 0.15, 0.35, 0.75)),
        ...arm('right', D('right', 0.4, 0.2, 0.4), D('right', 0.15, 0.35, 0.75)),
      ]},
      { time: 1.15, poses: [
        ...arm('left', D('left', 0.4, 0.2, 0.4), D('left', 0.1, 0.3, 0.8)),
        ...arm('right', D('right', 0.4, 0.2, 0.4), D('right', 0.1, 0.3, 0.8)),
        ...head(0.08, 0, 0),
      ]},
      { time: 1.35, poses: [
        ...arm('left', D('left', 0.4, 0.2, 0.4), D('left', 0.15, 0.35, 0.75)),
        ...arm('right', D('right', 0.4, 0.2, 0.4), D('right', 0.15, 0.35, 0.75)),
      ]},
      { time: 1.6, poses: [
        ...arm('left', D('left', 0.4, 0.2, 0.4), D('left', 0.08, 0.32, 0.82)),
        ...arm('right', D('right', 0.4, 0.2, 0.4), D('right', 0.08, 0.32, 0.82)),
        ...head(0.1, 0, 0),
      ]},
      { time: 1.95, poses: [
        ...arm('left', D('left', 0.38, 0.18, 0.38), D('left', 0.12, 0.28, 0.78)),
        ...arm('right', D('right', 0.38, 0.18, 0.38), D('right', 0.12, 0.28, 0.78)),
        ...head(0.06, 0, 0),
      ]},
      { time: 2.3, poses: [
        ...arm('left', D('left', 0.3, 0.1, 0.2), D('left', 0.1, 0.2, 0.3)),
        ...arm('right', D('right', 0.3, 0.1, 0.2), D('right', 0.1, 0.2, 0.3)),
      ]},
      { time: 2.6, poses: [] },
    ],
    expression: { name: 'happy', weight: 0.7 },
  },

  /** 发抖（冷）：双臂环抱自己缩成一团，快速小幅度抖动（循环 1.4s） */
  shiver: {
    name: 'shiver',
    loop: true,
    duration: 1.4,
    fadeIn: 0.4,
    fadeOut: 0.4,
    keyframes: [
      { time: 0.0, poses: [
        ...arm('left', D('left', 0.3, -0.1, 0.4), D('left', 0.4, -0.2, 0.7)),
        ...arm('right', D('right', 0.3, -0.1, 0.4), D('right', 0.4, -0.2, 0.7)),
        ...spine(0.25, 0, 0.025),
        ...head(0.2, 0, 0.02),
      ], hipsY: -0.05 },
      { time: 0.175, poses: [
        ...arm('left', D('left', 0.3, -0.1, 0.4), D('left', 0.4, -0.2, 0.7)),
        ...arm('right', D('right', 0.3, -0.1, 0.4), D('right', 0.4, -0.2, 0.7)),
        ...spine(0.25, 0, -0.025),
        ...head(0.2, 0, -0.02),
      ], hipsY: -0.05 },
      { time: 0.35, poses: [
        ...arm('left', D('left', 0.3, -0.1, 0.4), D('left', 0.4, -0.2, 0.7)),
        ...arm('right', D('right', 0.3, -0.1, 0.4), D('right', 0.4, -0.2, 0.7)),
        ...spine(0.25, 0, 0.025),
        ...head(0.2, 0, 0.02),
      ], hipsY: -0.05 },
      { time: 0.525, poses: [
        ...arm('left', D('left', 0.3, -0.1, 0.4), D('left', 0.4, -0.2, 0.7)),
        ...arm('right', D('right', 0.3, -0.1, 0.4), D('right', 0.4, -0.2, 0.7)),
        ...spine(0.25, 0, -0.025),
        ...head(0.2, 0, -0.02),
      ], hipsY: -0.05 },
      { time: 0.7, poses: [
        ...arm('left', D('left', 0.3, -0.1, 0.4), D('left', 0.4, -0.2, 0.7)),
        ...arm('right', D('right', 0.3, -0.1, 0.4), D('right', 0.4, -0.2, 0.7)),
        ...spine(0.25, 0, 0.025),
        ...head(0.2, 0, 0.02),
      ], hipsY: -0.05 },
      { time: 0.875, poses: [
        ...arm('left', D('left', 0.3, -0.1, 0.4), D('left', 0.4, -0.2, 0.7)),
        ...arm('right', D('right', 0.3, -0.1, 0.4), D('right', 0.4, -0.2, 0.7)),
        ...spine(0.25, 0, -0.025),
        ...head(0.2, 0, -0.02),
      ], hipsY: -0.05 },
      { time: 1.05, poses: [
        ...arm('left', D('left', 0.3, -0.1, 0.4), D('left', 0.4, -0.2, 0.7)),
        ...arm('right', D('right', 0.3, -0.1, 0.4), D('right', 0.4, -0.2, 0.7)),
        ...spine(0.25, 0, 0.025),
        ...head(0.2, 0, 0.02),
      ], hipsY: -0.05 },
      { time: 1.225, poses: [
        ...arm('left', D('left', 0.3, -0.1, 0.4), D('left', 0.4, -0.2, 0.7)),
        ...arm('right', D('right', 0.3, -0.1, 0.4), D('right', 0.4, -0.2, 0.7)),
        ...spine(0.25, 0, -0.025),
        ...head(0.2, 0, -0.02),
      ], hipsY: -0.05 },
      { time: 1.4, poses: [
        ...arm('left', D('left', 0.3, -0.1, 0.4), D('left', 0.4, -0.2, 0.7)),
        ...arm('right', D('right', 0.3, -0.1, 0.4), D('right', 0.4, -0.2, 0.7)),
        ...spine(0.25, 0, 0.025),
        ...head(0.2, 0, 0.02),
      ], hipsY: -0.05 },
    ],
    expression: { name: 'sad', weight: 0.4 },
  },

  /** 伸懒腰：双臂上举交叉伸展，先左倾后右倾，呼气放松 */
  stretch: {
    name: 'stretch',
    loop: false,
    duration: 2.6,
    fadeIn: 0.3,
    fadeOut: 0.4,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.5, poses: [
        ...arm('left', D('left', 0.2, 0.9, 0.1), D('left', 0.1, 0.85, 0.2)),
        ...arm('right', D('right', 0.2, 0.9, 0.1), D('right', 0.1, 0.85, 0.2)),
        ...head(-0.12, 0, 0),
        ...spine(-0.06, 0, 0),
      ]},
      { time: 0.9, poses: [
        ...arm('left', D('left', 0.25, 0.92, 0.08), D('left', 0.12, 0.88, 0.18)),
        ...arm('right', D('right', 0.15, 0.88, 0.12), D('right', 0.08, 0.83, 0.22)),
        ...head(-0.12, 0, 0.08),
        ...spine(-0.06, 0, 0.15),
      ]},
      { time: 1.3, poses: [
        ...arm('left', D('left', 0.2, 0.9, 0.1), D('left', 0.1, 0.85, 0.2)),
        ...arm('right', D('right', 0.2, 0.9, 0.1), D('right', 0.1, 0.85, 0.2)),
        ...head(-0.12, 0, 0),
        ...spine(-0.06, 0, 0),
      ]},
      { time: 1.7, poses: [
        ...arm('left', D('left', 0.15, 0.88, 0.12), D('left', 0.08, 0.83, 0.22)),
        ...arm('right', D('right', 0.25, 0.92, 0.08), D('right', 0.12, 0.88, 0.18)),
        ...head(-0.12, 0, -0.08),
        ...spine(-0.06, 0, -0.15),
      ]},
      { time: 2.0, poses: [
        ...arm('left', D('left', 0.2, 0.9, 0.1), D('left', 0.1, 0.85, 0.2)),
        ...arm('right', D('right', 0.2, 0.9, 0.1), D('right', 0.1, 0.85, 0.2)),
        ...head(-0.1, 0, 0),
        ...spine(-0.05, 0, 0),
      ]},
      { time: 2.3, poses: [
        ...arm('left', D('left', 0.3, 0.3, 0.2), D('left', 0.1, 0.2, 0.4)),
        ...arm('right', D('right', 0.3, 0.3, 0.2), D('right', 0.1, 0.2, 0.4)),
        ...head(0.12, 0, 0),
        ...spine(0.06, 0, 0),
      ]},
      { time: 2.6, poses: [] },
    ],
    expression: { name: 'relaxed', weight: 0.5 },
  },

  /** 偷看：双手捂眼（IK 贴眼部），头左右各探看一眼，再收手放下 */
  peek: {
    name: 'peek',
    loop: false,
    duration: 2.8,
    fadeIn: 0.25,
    fadeOut: 0.35,
    keyframes: [
      { time: 0.0, poses: [] },
      // 双手掌心盖住眼睛
      { time: 0.45, poses: () => [
        ...armReach('left', eyePoint('left'), poleCover('left')),
        ...armReach('right', eyePoint('right'), poleCover('right')),
        ...head(0.08, 0, 0),
      ]},
      // 从指缝向右看一眼
      { time: 0.95, poses: () => [
        ...armReach('left', eyePoint('left'), poleCover('left')),
        ...armReach('right', eyePoint('right'), poleCover('right')),
        ...head(0.02, -0.2, 0),
      ]},
      // 向左看一眼
      { time: 1.4, poses: () => [
        ...armReach('left', eyePoint('left'), poleCover('left')),
        ...armReach('right', eyePoint('right'), poleCover('right')),
        ...head(0.02, 0.2, 0),
      ]},
      // 捂紧回正
      { time: 1.8, poses: () => [
        ...armReach('left', eyePoint('left'), poleCover('left')),
        ...armReach('right', eyePoint('right'), poleCover('right')),
        ...head(0.08, 0, 0),
      ]},
      // 双手放至胸前
      { time: 2.2, poses: [
        ...arm('left', D('left', 0.45, 0.05, 0.25), D('left', 0.2, 0.12, 0.45)),
        ...arm('right', D('right', 0.45, 0.05, 0.25), D('right', 0.2, 0.12, 0.45)),
        ...head(0, 0, 0.06),
      ]},
      { time: 2.55, poses: [
        ...arm('left', D('left', 0.3, -0.1, 0.15), D('left', 0.12, 0.1, 0.28)),
        ...arm('right', D('right', 0.3, -0.1, 0.15), D('right', 0.12, 0.1, 0.28)),
      ]},
      { time: 2.8, poses: [] },
    ],
    expression: { name: 'surprised', weight: 0.5 },
  },

  /** 跳跃：下蹲蓄力 → 腾空双臂上举 → 落地缓冲 → 起身 */
  jump: {
    name: 'jump',
    loop: false,
    duration: 1.4,
    fadeIn: 0.12,
    fadeOut: 0.3,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.3, poses: [
        ...leg('left', -0.5, 0.8),
        ...leg('right', -0.5, 0.8),
        ...spine(0.25, 0, 0),
        ...arm('left', D('left', 0.3, -0.4, 0.2), D('left', 0.2, -0.2, 0.4)),
        ...arm('right', D('right', 0.3, -0.4, 0.2), D('right', 0.2, -0.2, 0.4)),
        ...head(0.1, 0, 0),
      ], hipsY: -0.15 },
      { time: 0.45, poses: [
        ...leg('left', 0.1, 0.15),
        ...leg('right', 0.1, 0.15),
        ...spine(-0.08, 0, 0),
        ...arm('left', D('left', 0.2, 0.9, 0.1), D('left', 0.1, 0.85, 0.2)),
        ...arm('right', D('right', 0.2, 0.9, 0.1), D('right', 0.1, 0.85, 0.2)),
        ...head(-0.12, 0, 0),
      ], hipsY: 0.25 },
      { time: 0.7, poses: [
        ...leg('left', -0.15, 0.4),
        ...leg('right', -0.15, 0.4),
        ...spine(-0.05, 0, 0),
        ...arm('left', D('left', 0.25, 0.85, 0.12), D('left', 0.12, 0.8, 0.22)),
        ...arm('right', D('right', 0.25, 0.85, 0.12), D('right', 0.12, 0.8, 0.22)),
        ...head(-0.1, 0, 0),
      ], hipsY: 0.2 },
      { time: 0.9, poses: [
        ...leg('left', -0.55, 0.85),
        ...leg('right', -0.55, 0.85),
        ...spine(0.22, 0, 0),
        ...arm('left', D('left', 0.35, 0.3, 0.2), D('left', 0.15, 0.2, 0.4)),
        ...arm('right', D('right', 0.35, 0.3, 0.2), D('right', 0.15, 0.2, 0.4)),
        ...head(0.08, 0, 0),
      ], hipsY: -0.12 },
      { time: 1.15, poses: [
        ...leg('left', -0.2, 0.3),
        ...leg('right', -0.2, 0.3),
        ...spine(0.08, 0, 0),
        ...arm('left', D('left', 0.25, 0.1, 0.15), D('left', 0.1, 0.1, 0.3)),
        ...arm('right', D('right', 0.25, 0.1, 0.15), D('right', 0.1, 0.1, 0.3)),
        ...head(0.03, 0, 0),
      ], hipsY: -0.05 },
      { time: 1.4, poses: [] },
    ],
    expression: { name: 'happy', weight: 0.8 },
  },

  // ===================================================================
  //  待机小动作组（idle_ 前缀）
  //  -------------------------------------------------------------------
  //  仅由 vrm-sdk.ts 的待机调度器随机播放（空闲 12-30s 一次），
  //  不进后端能力清单，不对用户/AI 暴露。
  //  特点：幅度小、一次性、淡入淡出长（柔和）、不带表情（兼容 0.x 模型）。
  //  被用户动作中断时不压栈恢复（isIdle 语义，见 vrm-sdk.ts）。
  // ===================================================================

  /** 左顾右盼：头部缓慢左看 → 停顿 → 右看 → 回正 */
  idle_look_around: {
    name: 'idle_look_around',
    loop: false,
    duration: 3.4,
    fadeIn: 0.5,
    fadeOut: 0.6,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.7, poses: [
        ...neck(0, 0.22, 0),
        ...head(0.02, 0.5, 0),
      ] },
      { time: 1.4, poses: [
        ...neck(0, 0.22, 0),
        ...head(0.02, 0.5, 0),
      ] },
      { time: 2.1, poses: [
        ...neck(0, -0.2, 0),
        ...head(0.04, -0.46, 0),
      ] },
      { time: 2.7, poses: [
        ...neck(0, -0.2, 0),
        ...head(0.04, -0.46, 0),
      ] },
      { time: 3.4, poses: [] },
    ],
  },

  /** 重心切换：身体倾向一侧（同侧膝微屈）→ 换另一侧 → 回正 */
  idle_shift_weight: {
    name: 'idle_shift_weight',
    loop: false,
    duration: 3.8,
    fadeIn: 0.5,
    fadeOut: 0.6,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.9, poses: [
        ...spine(0, 0, 0.05),
        ...chest(0, 0, 0.07),
        ...head(0, 0, -0.06),
        ...leg('left', -0.06, 0.1),
      ], hipsY: -0.015 },
      { time: 1.7, poses: [
        ...spine(0, 0, 0.05),
        ...chest(0, 0, 0.07),
        ...head(0, 0, -0.06),
        ...leg('left', -0.06, 0.1),
      ], hipsY: -0.015 },
      { time: 2.6, poses: [
        ...spine(0, 0, -0.05),
        ...chest(0, 0, -0.07),
        ...head(0, 0, 0.06),
        ...leg('right', -0.06, 0.1),
      ], hipsY: -0.015 },
      { time: 3.1, poses: [
        ...spine(0, 0, -0.05),
        ...chest(0, 0, -0.07),
        ...head(0, 0, 0.06),
        ...leg('right', -0.06, 0.1),
      ], hipsY: -0.015 },
      { time: 3.8, poses: [] },
    ],
  },

  /** 挠头：右手抬到头侧（IK 贴耳上方）轻挠 3 下 → 放下，头微倾向手 */
  idle_scratch_head: {
    name: 'idle_scratch_head',
    loop: false,
    duration: 3.2,
    fadeIn: 0.4,
    fadeOut: 0.5,
    keyframes: [
      { time: 0.0, poses: [] },
      // 手贴上右头侧，头倾向手
      { time: 0.6, poses: () => [
        ...armReach('right', headSidePoint('right'), poleFace('right')),
        ...head(0.05, -0.12, 0.1),
      ] },
      // 挠第 1 下（手小幅下移）
      { time: 1.05, poses: () => [
        ...armReach('right', headSidePoint('right').add(new THREE.Vector3(0, -0.02, 0.015)), poleFace('right')),
        ...head(0.06, -0.12, 0.11),
      ] },
      // 挠第 2 下（回上）
      { time: 1.5, poses: () => [
        ...armReach('right', headSidePoint('right').add(new THREE.Vector3(0, 0.015, -0.01)), poleFace('right')),
        ...head(0.05, -0.12, 0.1),
      ] },
      // 挠第 3 下
      { time: 1.95, poses: () => [
        ...armReach('right', headSidePoint('right').add(new THREE.Vector3(0, -0.02, 0.015)), poleFace('right')),
        ...head(0.06, -0.12, 0.11),
      ] },
      // 停留片刻
      { time: 2.35, poses: () => [
        ...armReach('right', headSidePoint('right'), poleFace('right')),
        ...head(0.05, -0.12, 0.1),
      ] },
      { time: 3.2, poses: [] },
    ],
  },

  /** 转肩：双肩微耸 → 向后绕环 → 放下（胸廓随动） */
  idle_shoulder_roll: {
    name: 'idle_shoulder_roll',
    loop: false,
    duration: 3.0,
    fadeIn: 0.4,
    fadeOut: 0.5,
    keyframes: [
      { time: 0.0, poses: [] },
      // 耸肩（手臂略抬、略前）
      { time: 0.6, poses: [
        ...arm('left', D('left', 0.3, -0.8, 0.12), D('left', 0.2, -0.85, 0.25)),
        ...arm('right', D('right', 0.3, -0.8, 0.12), D('right', 0.2, -0.85, 0.25)),
        ...chest(-0.04, 0, 0),
      ], hipsY: 0.01 },
      // 向后绕（手臂略后摆、胸微扩）
      { time: 1.2, poses: [
        ...arm('left', D('left', 0.35, -0.75, -0.15), D('left', 0.25, -0.8, -0.05)),
        ...arm('right', D('right', 0.35, -0.75, -0.15), D('right', 0.25, -0.8, -0.05)),
        ...chest(-0.08, 0, 0),
        ...head(-0.05, 0, 0),
      ], hipsY: 0.015 },
      // 回到前侧（再绕半圈）
      { time: 1.9, poses: [
        ...arm('left', D('left', 0.3, -0.8, 0.12), D('left', 0.2, -0.85, 0.25)),
        ...arm('right', D('right', 0.3, -0.8, 0.12), D('right', 0.2, -0.85, 0.25)),
        ...chest(-0.04, 0, 0),
      ], hipsY: 0.01 },
      { time: 2.4, poses: [
        ...arm('left', D('left', 0.22, -0.9, 0.05), D('left', 0.15, -0.92, 0.2)),
        ...arm('right', D('right', 0.22, -0.9, 0.05), D('right', 0.15, -0.92, 0.2)),
        ...chest(0.02, 0, 0),
      ] },
      { time: 3.0, poses: [] },
    ],
  },

  /** 叹气：吸气（胸起、肩微抬）→ 呼气垂肩低头 */
  idle_sigh: {
    name: 'idle_sigh',
    loop: false,
    duration: 2.8,
    fadeIn: 0.4,
    fadeOut: 0.5,
    keyframes: [
      { time: 0.0, poses: [] },
      // 吸气：胸微扩、肩微抬、头微仰
      { time: 0.8, poses: [
        ...chest(-0.07, 0, 0),
        ...head(-0.06, 0, 0),
        ...arm('left', D('left', 0.28, -0.82, 0.08), D('left', 0.18, -0.88, 0.22)),
        ...arm('right', D('right', 0.28, -0.82, 0.08), D('right', 0.18, -0.88, 0.22)),
      ], hipsY: 0.01 },
      // 呼气：胸塌、肩垂、头低
      { time: 1.7, poses: [
        ...chest(0.09, 0, 0),
        ...spine(0.05, 0, 0),
        ...head(0.16, 0, 0),
        ...arm('left', D('left', 0.08, -0.98, 0.03), D('left', 0.06, -0.95, 0.15)),
        ...arm('right', D('right', 0.08, -0.98, 0.03), D('right', 0.06, -0.95, 0.15)),
      ], hipsY: -0.02 },
      { time: 2.2, poses: [
        ...chest(0.06, 0, 0),
        ...spine(0.03, 0, 0),
        ...head(0.1, 0, 0),
      ], hipsY: -0.01 },
      { time: 2.8, poses: [] },
    ],
  },

  /** 脚尖点地：右脚尖轻点两下（膝微屈抬起），上身基本不动 */
  idle_foot_tap: {
    name: 'idle_foot_tap',
    loop: false,
    duration: 2.6,
    fadeIn: 0.35,
    fadeOut: 0.45,
    keyframes: [
      { time: 0.0, poses: [] },
      { time: 0.45, poses: [
        ...leg('right', -0.1, 0.22),
        ...head(0.04, 0, 0),
      ], hipsY: -0.01 },
      { time: 0.85, poses: [
        ...leg('right', 0.0, 0.04),
      ] },
      { time: 1.25, poses: [
        ...leg('right', -0.1, 0.22),
        ...head(0.04, 0, 0),
      ], hipsY: -0.01 },
      { time: 1.65, poses: [
        ...leg('right', 0.0, 0.04),
      ] },
      { time: 2.1, poses: [
        ...leg('right', -0.04, 0.08),
      ] },
      { time: 2.6, poses: [] },
    ],
  },
}

/**
 * 把程序化动作 MotionDef 转换为统一的 VRMAnimation 对象。
 *
 * 与 vrm-fbx.ts 的 buildVrmAnimationFromMixamo / vrm-vrma.ts 的 .vrma 加载器
 * 输出完全相同的结构，由 vrm-sdk.ts 的 createVRMAnimationClip 统一处理坐标系镜像
 * （VRM 0.x 的 quaternion x/z 分量取反），保证三种动作源方向一致。
 *
 * 转换流程：
 *  1. 关键帧的"绝对旋转"（相对 T-pose）→ quaternion（优先用 quaternion 字段，否则 euler 转换）
 *  2. 未列出的骨骼用 computeIdlePose 填充（与 idle 姿态一致，动作结束自然回待机）
 *  3. hipsY 轨道：处理髋部 Y 轴偏移（跳跃、坐下等）
 *  4. 表情按 fade in/hold/fade out 时序写入 NumberKeyframeTrack
 *
 * 关键：computeIdlePose 返回的是 +Z 朝向语义的 quaternion，与关键帧同语义，
 *      同轨道送入 createVRMAnimationClip 后由库统一镜像（VRM 0.x），无需手动处理。
 *
 * @param def 动作定义
 * @returns VRMAnimation 对象（送入 createVRMAnimationClip 生成 AnimationClip）
 */
export function poseMotionToVRMAnimation(def: MotionDef): VRMAnimation {
  const vrmAnimation = new VRMAnimation()
  vrmAnimation.duration = def.duration
  vrmAnimation.restHipsPosition.set(0, 1.0, 0)

  // 待机姿态填充表（未列出骨骼的回退姿态，与 idle 完全一致）
  const idlePose = computeIdlePose()
  const identityQuat = new THREE.Quaternion()

  // 惰性关键帧求值：IK 目标点依赖体型档案，必须在此时（clip 构建时）才计算
  const resolvedFrames = def.keyframes.map((kf) =>
    typeof kf.poses === 'function' ? kf.poses() : kf.poses,
  )

  // 收集所有涉及的骨骼：待机姿态全部 + 关键帧出现过的
  const boneSet = new Set<BoneName>()
  for (const bone of idlePose.keys()) boneSet.add(bone)
  for (const poses of resolvedFrames) {
    for (const p of poses) boneSet.add(p.bone)
  }

  const times = def.keyframes.map((kf) => kf.time)

  const euler = new THREE.Euler()
  const quat = new THREE.Quaternion()

  for (const bone of boneSet) {
    const idleQuat = idlePose.get(bone) ?? identityQuat
    const values: number[] = []
    for (const poses of resolvedFrames) {
      const kfPose = poses.find((p) => p.bone === bone)
      if (kfPose) {
        if (kfPose.quaternion) {
          // 优先使用四元数（方向对齐法）
          quat.fromArray(kfPose.quaternion)
        } else if (kfPose.rotation) {
          // 欧拉角转换
          euler.set(kfPose.rotation[0], kfPose.rotation[1], kfPose.rotation[2], 'XYZ')
          quat.setFromEuler(euler)
        } else {
          quat.copy(idleQuat)
        }
      } else {
        quat.copy(idleQuat)
      }
      values.push(quat.x, quat.y, quat.z, quat.w)
    }
    const track = new THREE.QuaternionKeyframeTrack(
      `${bone}.quaternion`,
      times,
      values,
    )
    vrmAnimation.humanoidTracks.rotation.set(bone as VRMHumanBoneName, track)
  }

  // 处理 hipsY 轨道（髋部 Y 轴偏移）
  const hasHipsY = def.keyframes.some((kf) => kf.hipsY !== undefined)
  if (hasHipsY) {
    const hipsTimes: number[] = []
    const hipsValues: number[] = []
    for (const kf of def.keyframes) {
      hipsTimes.push(kf.time)
      const y = kf.hipsY ?? 0
      // hips.position 轨道格式：[x, y, z]，只改 y
      hipsValues.push(0, 1.0 + y, 0) // restHipsPosition.y = 1.0
    }
    const hipsTrack = new THREE.VectorKeyframeTrack(
      'hips.position',
      hipsTimes,
      hipsValues,
    )
    vrmAnimation.humanoidTracks.translation.set('hips', hipsTrack)
  }

  if (def.expression) {
    const exprName = def.expression.name as VRMExpressionPresetName
    const targetWeight = def.expression.weight
    const fadeOutStart = Math.max(def.fadeIn, def.duration - def.fadeOut)
    const exprTimes = [0, def.fadeIn, fadeOutStart, def.duration]
    const exprValues = [0, targetWeight, targetWeight, 0]
    const exprTrack = new THREE.NumberKeyframeTrack(
      `${exprName}.weight`,
      exprTimes,
      exprValues,
    )
    vrmAnimation.expressionTracks.preset.set(exprName, exprTrack)
  }

  return vrmAnimation
}

/** 获取所有可用动作名（供前端列表展示） */
export function getAvailableMotions(): string[] {
  return Object.keys(MOTION_LIBRARY)
}
