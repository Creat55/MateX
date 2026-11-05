/**
 * VRM 3D 渲染引擎（引擎层）。
 *
 * 架构定位（动作 → 引擎 → 模型）：
 *  - 模型层（vrm-loader.ts）：VRM 加载、版本适配（rotateVRM0）、SpringBone 初始化
 *  - 引擎层（本文件）：场景管理、渲染循环、AnimationMixer 统一驱动
 *  - 动作层（vrm-pose/vrm-fbx/vrm-vrma）：生成 VRMAnimation 对象
 *
 * 引擎层职责：
 *  1. createVrmScene(canvas) — 创建 Three.js Scene/Camera/Renderer（透明背景）
 *  2. loadVrmModel(url) — 调用模型层加载 VRM，挂到 scene，应用基础姿态
 *  3. 渲染循环：mixer.update + idle 微动画 + 眨眼 + 表情 + vrm.update
 *  4. playVrmMotion / playVrmClipMotion — 统一动作播放管线
 *  5. setLookAt / setExpression — 视线追踪 + 表情驱动
 *  6. measureBounds — 测量包围盒（窗口尺寸 + bounds 上报）
 *
 * 关键设计：
 *  - 不再设置 modelBaseRotationY：模型朝向由 vrm-loader.ts 的 VRMUtils.rotateVRM0 处理
 *    （VRM 0.x 旋转 Math.PI，VRM 1.0 不旋转）。引擎层不再触碰 scene.rotation，
 *    仅叠加用户旋转（userRotation）。
 *  - idle 状态：applyBasePose 让手臂下垂，呼吸用 chest scale.y，不旋转 spine/head
 *    （避免破坏 SpringBone 物理稳定性，头发/裙摆自然下垂）。
 *  - 动作播放：三种动作源都走 createVRMAnimationClip + AnimationMixer，由 pixiv 库
 *    统一处理坐标系镜像（VRM 0.x quaternion x/z 取反），方向一致。
 *
 * SpringBone 重置时机（关键，修复头发散开 bug）：
 *  SpringBone 物理基于骨骼"世界矩阵"记录初始态（_initialLocalRotation /
 *  _currentTail / _prevTail）。任何改变骨骼世界矩阵的操作后都必须重新 reset：
 *    1. loadVrmModel 后（applyBasePose 改了骨骼 local rotation）
 *    2. 渲染循环中 applyBasePose 后（每帧 set local rotation）
 *  第 1 点由 reinitSpringBone() 封装；第 2 点在 updateIdleAnimation 内部
 *  调用 updateMatrixWorld(true) 确保 vrm.update 读取到最新世界矩阵。
 *  xiaoyu 模型头发更长/弹簧更硬，对此问题放大最明显，其他模型不敏感所以看不出。
 *
 * 缩放设计（vrm-view.ts）：模型永不缩放/移动，相机加载时摆好一次永不移动，
 * scale 只调窗口像素尺寸。SpringBone 世界矩阵与缩放完全解耦，物理永远稳定。
 */

import * as THREE from 'three'
import { createVRMAnimationClip } from '@pixiv/three-vrm-animation'
import type { VRM } from '@pixiv/three-vrm'
import {
  loadVrm,
  resetSpringBone,
  measureVrmBoundsTight,
  disposeVrm as disposeVrmModel,
} from './vrm-loader'
import { computeCameraFit, type CameraFit, type ModelBounds } from './vrm-view'
import { MOTION_LIBRARY, poseMotionToVRMAnimation, applyBasePose, measureBodyProfile, setBodyProfile } from './vrm-pose'
import { loadMixamoClip } from './vrm-fbx'
import { loadVrmaClip } from './vrm-vrma'

/**
 * VRM 渲染场景句柄。
 *
 * 持有 Three.js 的 Scene/Camera/Renderer 和时钟，以及渲染循环控制。
 * VRM 模型通过 loadVrmModel 加载后挂到 scene 上。
 */
export interface VrmSceneHandle {
  scene: THREE.Scene
  camera: THREE.PerspectiveCamera
  renderer: THREE.WebGLRenderer
  clock: THREE.Clock
  /** 渲染循环的 requestAnimationFrame id（null 表示未启动） */
  rafId: number | null
  /** 当前已加载的 VRM 实例（未加载时为 null） */
  vrm: VRM | null
  /** 每帧回调（用于上报 bounds、更新状态机等） */
  onTick: ((delta: number) => void) | null
  /** 自动眨眼状态机（内部使用） */
  blinkState: BlinkState
  /** 表情渐变状态机（记录每个表情的目标权重和当前权重） */
  expressionTransitions: Map<string, { current: number; target: number; speed: number }>
  /** 用户手动俯仰偏移（弧度）：叠加到 scene.rotation.x（偏航由鼠标事件直接累加 scene.rotation.y） */
  userRotation: { x: number }
  /** 相机取景参数（loadVrmModel 时计算一次，恒定；缩放只调窗口大小，相机永不移动） */
  cameraFit: CameraFit | null
  /** 待机姿态精确包围盒（loadVrmModel 时测量一次，恒定；穿透上报用） */
  idleBounds: ModelBounds | null
  /** AnimationMixer（统一驱动 clip 动画，三种动作源共用） */
  mixer: THREE.AnimationMixer | null
  /** 当前正在播放的 clip action（用于 fade out 切换） */
  currentClipAction: THREE.AnimationAction | null
  /** 当前动作元信息（null = 待机中）。用于时长计时和自动恢复。 */
  currentMotion: CurrentMotionMeta | null
  /** 被中断的动作栈（后进先出）。新动作打断时压栈，结束后弹栈恢复。 */
  motionStack: MotionStackEntry[]
  /** 距下次随机待机小动作的剩余秒数（无动作时倒计时，到 0 随机播放 idle_ 小动作） */
  nextIdleMotionIn: number
}

/** 当前动作的元信息 */
interface CurrentMotionMeta {
  name: string
  /** 已播放时长（秒） */
  elapsed: number
  /** 最大时长（秒），超过后 fade out。0 = 无限制（手动停止） */
  duration: number
  /** 是否循环（LoopRepeat/LoopOnce） */
  loop: boolean
  /** 来源类型：file（FBX/VRMA 文件加载）或 pose（程序化关键帧转 clip） */
  source: 'file' | 'pose'
  /** 是否正在 fade out（等待完成后切换下一个动作） */
  fadingOut: boolean
  /** fade out 已进行时长（秒），超过 FADE_OUT_TIME 后强制清理弹栈 */
  fadeOutElapsed: number
  /** 是否待机小动作（idle_ 前缀）：被新动作中断时不压栈恢复 */
  isIdle: boolean
}

/** fade out 持续时长（秒），与 playClip 的 fadeTime 对齐 */
const FADE_OUT_TIME = 0.3

/** 动作栈条目：被中断动作的快照 */
interface MotionStackEntry {
  name: string
  elapsed: number
  duration: number
  loop: boolean
  source: 'file' | 'pose'
}

/** 自动眨眼状态机 */
interface BlinkState {
  nextBlinkIn: number
  blinkProgress: number
  isBlinking: boolean
}

/** 眨眼间隔范围（秒） */
const BLINK_INTERVAL_MIN = 2.0
const BLINK_INTERVAL_MAX = 4.5
/** 一次眨眼的总时长（秒） */
const BLINK_DURATION = 0.18

/** 呼吸动画的累计时间（秒） */
let idleAnimTime = 0

/**
 * 创建 VRM 渲染场景。
 *
 * @param canvas HTMLCanvasElement 渲染目标
 * @param width 初始宽度（像素）
 * @param height 初始高度（像素）
 * @returns 场景句柄（已启动渲染循环）
 */
export function createVrmScene(
  canvas: HTMLCanvasElement,
  width: number,
  height: number,
): VrmSceneHandle {
  const scene = new THREE.Scene()

  // 透视相机：30° 视场，近裁面 0.1，远裁面 20
  // 相机放在 +Z 轴上看向原点（-Z 方向）
  // VRM 模型朝向由 vrm-loader.ts 的 VRMUtils.rotateVRM0 处理：
  //   - VRM 0.x：scene.rotation.y = Math.PI（让正面朝向 +Z 相机）
  //   - VRM 1.0：不旋转（已朝 +Z）
  const camera = new THREE.PerspectiveCamera(30, width / height, 0.1, 20)
  camera.position.set(0, 1.35, 2.2)
  camera.lookAt(0, 1.35, 0)

  // 透明背景渲染器
  const renderer = new THREE.WebGLRenderer({
    canvas,
    alpha: true,
    antialias: true,
    premultipliedAlpha: false,
  })
  // pixelRatio 取设备值但限制上限 2.0（过高浪费 GPU，缩放后细节仍清晰）
  renderer.setPixelRatio(Math.min(window.devicePixelRatio, 2.0))
  renderer.setSize(width, height, false)
  renderer.outputColorSpace = THREE.SRGBColorSpace

  // 灯光：主方向光 + 半球光 + 环境光，保证 MToon 材质明亮不灰暗
  const dirLight = new THREE.DirectionalLight(0xffffff, 1.5)
  dirLight.position.set(1, 1.5, 1).normalize()
  scene.add(dirLight)
  const hemiLight = new THREE.HemisphereLight(0xffffff, 0xcccccc, 1.0)
  scene.add(hemiLight)
  const ambLight = new THREE.AmbientLight(0xffffff, 0.5)
  scene.add(ambLight)

  const clock = new THREE.Clock()

  const handle: VrmSceneHandle = {
    scene,
    camera,
    renderer,
    clock,
    rafId: null,
    vrm: null,
    onTick: null,
    blinkState: {
      nextBlinkIn: randomBlinkInterval(),
      blinkProgress: 0,
      isBlinking: false,
    },
    expressionTransitions: new Map(),
    userRotation: { x: 0 },
    cameraFit: null,
    idleBounds: null,
    mixer: null,
    currentClipAction: null,
    currentMotion: null,
    motionStack: [],
    nextIdleMotionIn: randomIdleMotionInterval(),
  }

  // 启动渲染循环
  const animate = () => {
    handle.rafId = requestAnimationFrame(animate)
    try {
      const delta = Math.min(clock.getDelta(), 0.1)
      if (handle.vrm) {
        idleAnimTime += delta

        // 1. 动作时长计时 + 栈恢复（在 mixer update 之前检查）
        updateMotionStateMachine(handle, delta)

        // 1.5 随机待机小动作调度（无动作时倒计时，到 0 播放 idle_ 小动作）
        updateIdleMotionScheduler(handle, delta)

        // 2. mixer 驱动 clip 动画：三种动作源都走 AnimationMixer
        const clipActive = handle.currentClipAction !== null && handle.currentClipAction.isRunning()
        if (handle.mixer) {
          handle.mixer.update(delta)
        }
        // 3. idle 微动画：呼吸 + applyBasePose（仅无动作时）
        updateIdleAnimation(handle, clipActive)
        // 4. 眨眼 + 表情渐变
        updateBlink(handle, delta)
        updateExpressionTransitions(handle, delta)
        // 5. 动作播放期间禁用 LookAt，防止 vrm.update() 内部覆盖 head 骨骼旋转
        const lookAt = handle.vrm.lookAt
        if (lookAt) {
          lookAt.autoUpdate = !clipActive
        }
        // 6. VRM 内部更新（SpringBone 物理 + LookAt + Expression 插值）
        handle.vrm.update(delta)
      }
      if (handle.onTick) {
        handle.onTick(delta)
      }
      renderer.render(scene, camera)
    } catch (e) {
      console.error('[VRM] render frame error:', e)
    }
  }
  animate()

  return handle
}

/**
 * 更新待机微动画：呼吸 + applyBasePose。
 *
 * 设计原则：
 *  - 呼吸（chest scale.y）：不冲突，始终应用（scale 不影响 SpringBone 物理）
 *  - applyBasePose：仅无动作时应用，让手臂下垂（覆盖 mixer fade out 残留）
 *  - 【不添加 spine/head 旋转微摆】——
 *    SpringBone 物理基于 head/spine 的世界矩阵计算，每帧 set rotation 会让
 *    世界矩阵抖动，SpringBone 被反复"甩"动，头发无法稳定下垂（散开飘起）。
 *    头发/裙摆自然下垂需要 head/spine 保持稳定（rotation = 0）。
 *    待机的"活气"由呼吸（scale.y）+ 自动眨眼 + 视线追踪提供。
 *
 * 关键修复（头发散开 bug）：
 *  applyBasePose 改了骨骼 local rotation 后，必须立即 updateMatrixWorld(true)
 *  刷新世界矩阵，否则下一步 vrm.update 内的 SpringBone 会读到陈旧世界矩阵
 *  （上一帧的值），物理计算基于错误姿态 → 头发从散开态开始模拟。
 *  xiaoyu 模型头发长/弹簧硬，对此问题放大最明显。
 *
 * 用户旋转（userRotation）：
 *  - x（俯仰）：直接 set 到 scene.rotation.x
 *  - y（偏航）：由鼠标事件直接累加到 scene.rotation.y（增量式），
 *    updateIdleAnimation 不触碰 rotation.y，保留 vrm-loader 设置的基础朝向 +
 *    鼠标事件累计的偏航
 */
function updateIdleAnimation(handle: VrmSceneHandle, clipActive = false): void {
  const vrm = handle.vrm
  if (!vrm?.humanoid) return
  const t = idleAnimTime

  // 1. 呼吸：upperChest 或 chest 的 scale.y 微调
  const breathBone = vrm.humanoid.getNormalizedBoneNode('upperChest')
    ?? vrm.humanoid.getNormalizedBoneNode('chest')
    ?? vrm.humanoid.getNormalizedBoneNode('spine')
  if (breathBone) {
    const breathScale = 1.0 + Math.sin(t * Math.PI * 2 / 4.0) * 0.025
    breathBone.scale.y = breathScale
  }

  // 2. 俯仰角（userRotation.x）：直接 set 到 scene.rotation.x
  //    rotation.y 不触碰（保留 vrm-loader 的基础朝向 + 鼠标事件累加的偏航）
  vrm.scene.rotation.x = handle.userRotation.x
  vrm.scene.rotation.z = 0

  // 3. 待机姿态（骨骼级别，仅无动作时应用）
  if (!clipActive && !handle.currentMotion) {
    applyBasePose(vrm)
  }

  // 4. 关键：强制刷新世界矩阵。
  //    上面的 applyBasePose / breathBone.scale.y / scene.rotation.x 都改了 local 变换，
  //    但 three.js 的 worldMatrix 是惰性更新的（renderer.render 时才批量更新）。
  //    下一步 vrm.update 内的 SpringBone 会读取骨骼 worldMatrix 做物理计算，
  //    若不刷新会读到上一帧的陈旧值 → 头发基于错误姿态模拟 → 散开飘起。
  vrm.scene.updateMatrixWorld(true)
}

/** 随机生成下次眨眼间隔（秒） */
function randomBlinkInterval(): number {
  return BLINK_INTERVAL_MIN + Math.random() * (BLINK_INTERVAL_MAX - BLINK_INTERVAL_MIN)
}

/**
 * 更新自动眨眼状态机。
 *
 * 流程：等待 → 闭眼（BLINK_DURATION/2）→ 睁眼（BLINK_DURATION/2）→ 等待
 * 眨眼时设置 blink 表情权重为 sin 曲线（0→1→0）。
 */
function updateBlink(handle: VrmSceneHandle, delta: number): void {
  const vrm = handle.vrm
  if (!vrm?.expressionManager) return
  const st = handle.blinkState

  if (!st.isBlinking) {
    st.nextBlinkIn -= delta
    if (st.nextBlinkIn <= 0) {
      st.isBlinking = true
      st.blinkProgress = 0
    }
  } else {
    st.blinkProgress += delta / BLINK_DURATION
    if (st.blinkProgress >= 1) {
      st.isBlinking = false
      st.blinkProgress = 0
      st.nextBlinkIn = randomBlinkInterval()
      vrm.expressionManager.setValue('blink', 0)
    } else {
      const weight = Math.sin(st.blinkProgress * Math.PI)
      vrm.expressionManager.setValue('blink', weight)
    }
  }
}

/**
 * 更新表情渐变。
 *
 * setExpressionWithFade 注册目标权重和渐变速度，
 * 每帧用指数衰减逼近目标值，实现自然过渡。
 */
function updateExpressionTransitions(handle: VrmSceneHandle, delta: number): void {
  const vrm = handle.vrm
  if (!vrm?.expressionManager) return
  const entries = handle.expressionTransitions
  if (entries.size === 0) return

  for (const [name, tr] of entries) {
    const factor = 1 - Math.exp(-tr.speed * delta)
    tr.current += (tr.target - tr.current) * factor
    vrm.expressionManager.setValue(name, tr.current)
    if (tr.target === 0 && Math.abs(tr.current) < 0.001) {
      entries.delete(name)
    }
  }
}

/**
 * 重新初始化 SpringBone（基于当前骨骼姿态记录初始态）。
 *
 * 封装三步：applyBasePose → updateMatrixWorld → resetSpringBone。
 * 调用时机：loadVrmModel 加载新模型后（模型 scale 恒 1、position 恒 0，
 * 骨骼世界矩阵只受骨骼 local rotation 影响，之后不会再变，只需初始化一次）。
 *
 * @param handle 场景句柄
 */
export function reinitSpringBone(handle: VrmSceneHandle): void {
  const vrm = handle.vrm
  if (!vrm) return
  // 1. 应用基础姿态（手臂下垂），必须在 resetSpringBone 之前
  applyBasePose(vrm)
  // 2. 强制刷新世界矩阵（applyBasePose 只改 local rotation，worldMatrix 是陈旧的）
  //    SpringBone.reset() 读取骨骼 worldMatrix 记录 _initialLocalRotation /
  //    _currentTail / _prevTail，不刷新会基于错误姿态初始化 → 头发散开
  vrm.scene.updateMatrixWorld(true)
  // 3. 重置 SpringBone：基于当前骨骼世界矩阵重新记录初始态
  resetSpringBone(vrm)
}

/**
 * 加载 VRM 模型并挂到场景。
 *
 * 委托模型层 vrm-loader.ts 完成：
 *  1. GLTFLoader + VRMLoaderPlugin 加载 .vrm
 *  2. VRMUtils.rotateVRM0 自动适配版本（VRM 0.x 旋转 Math.PI，1.0 不旋转）
 *  3. 修复纹理色彩空间
 *  4. vrm.update(0) 初始化 SpringBone / LookAt / Expression
 *
 * 引擎层额外处理：
 *  - 清除旧模型资源
 *  - reinitSpringBone 让手臂下垂 + 基于下垂态重置 SpringBone（头发自然下垂）
 *  - 测量待机姿态精确包围盒（idleBounds，穿透上报用，恒定）
 *  - 摆相机一次（cameraFit，恒定；之后缩放只调窗口大小，相机永不移动）
 *
 * @param handle 场景句柄
 * @param url .vrm 文件 URL
 * @returns 加载的 VRM 实例
 */
export async function loadVrmModel(handle: VrmSceneHandle, url: string): Promise<VRM> {
  // 清除旧模型
  if (handle.vrm) {
    handle.scene.remove(handle.vrm.scene)
    disposeVrmModel(handle.vrm)
  }

  // 模型层加载（含版本适配 + SpringBone 初始化）
  const vrm = await loadVrm(url)
  handle.scene.add(vrm.scene)
  handle.vrm = vrm

  // 实测体型档案并注入动作层（T-pose 状态下测量，reinitSpringBone 会改骨骼姿态，
  // 必须先测）。两骨 IK（托腮/擦汗/捂脸等手到头动作）依赖肩位置/臂长/头部尺寸，
  // 实测后才能适配高个/Q版不同比例模型。骨骼缺失时返回 null → 保持默认档案。
  setBodyProfile(measureBodyProfile(vrm))

  // 清空 clip 缓存（clip 绑定到特定 VRM 骨骼，切换模型后需重新 retarget）
  clearClipCache()

  // 重置 mixer（旧 mixer 绑定到旧 vrm.scene，需重建）
  handle.mixer = null
  handle.currentClipAction = null
  handle.currentMotion = null
  handle.motionStack = []
  handle.nextIdleMotionIn = randomIdleMotionInterval()

  // 重新初始化 SpringBone（基于下垂态记录初始态，内部已刷新世界矩阵）
  reinitSpringBone(handle)

  // 测量待机姿态精确包围盒（骨骼已下垂 + 世界矩阵已刷新，reinitSpringBone 保证）。
  // 模型 scale/position 恒定，此包围盒终身有效（用户旋转 scene 时由上报方
  // 用 matrixWorld 变换角点，包围盒本身不变）。
  handle.idleBounds = measureVrmBoundsTight(vrm)

  // 摆相机一次：基于待机包围盒取景，模型紧贴视野不裁剪。
  // 之后缩放只调窗口像素尺寸（vrm-view.ts），相机永不移动。
  const fit = computeCameraFit(handle.idleBounds, handle.camera.fov)
  handle.cameraFit = fit
  handle.camera.aspect = fit.aspect
  handle.camera.updateProjectionMatrix()
  handle.camera.position.set(fit.lookAt.x, fit.lookAt.y, fit.lookAt.z + fit.distance)
  handle.camera.lookAt(fit.lookAt)

  return vrm
}

// =====================================================================
//  测量 / 视线 / 表情（供前端调用）
// =====================================================================

/** 视线追踪目标对象（复用单个 Object3D） */
let lookAtTarget: THREE.Object3D | null = null

/**
 * 设置 VRM 视线追踪目标。
 *
 * @param vrm VRM 实例
 * @param x 目标 X 坐标（世界坐标）
 * @param y 目标 Y 坐标（世界坐标）
 * @param z 目标 Z 坐标（世界坐标），默认 0
 */
export function setLookAt(vrm: VRM, x: number, y: number, z = 0): void {
  if (!vrm.lookAt) return
  if (!lookAtTarget) {
    lookAtTarget = new THREE.Object3D()
  }
  lookAtTarget.position.set(x, y, z)
  if (!lookAtTarget.parent) {
    vrm.scene.parent?.add(lookAtTarget)
  }
  vrm.lookAt.target = lookAtTarget
}

/** 设置 VRM 表情权重 */
export function setExpression(vrm: VRM, name: string, weight: number): void {
  if (vrm.expressionManager) {
    vrm.expressionManager.setValue(name, weight)
  }
}

/**
 * 带渐变的表情设置（通过 expressionTransitions 驱动）。
 *
 * @param handle 场景句柄
 * @param name 表情名
 * @param targetWeight 目标权重 0~1
 * @param fadeSpeed 渐变速度（越大越快，建议 5~15）
 */
export function setExpressionWithFade(
  handle: VrmSceneHandle,
  name: string,
  targetWeight: number,
  fadeSpeed = 8,
): void {
  const existing = handle.expressionTransitions.get(name)
  if (existing) {
    existing.target = targetWeight
    existing.speed = fadeSpeed
  } else {
    const current = handle.vrm?.expressionManager?.getValue(name) ?? 0
    handle.expressionTransitions.set(name, { current, target: targetWeight, speed: fadeSpeed })
  }
}

// =====================================================================
//  动作播放统一管线（三种动作源 → VRMAnimation → createVRMAnimationClip → AnimationMixer）
// =====================================================================

/**
 * clip 缓存：name → AnimationClip（避免重复加载 + retarget / 转换）。
 *
 * 三种来源共享：
 *  - vrm-fbx.ts 的 loadMixamoClip（FBX retarget）
 *  - vrm-vrma.ts 的 loadVrmaClip（.vrma 加载）
 *  - 本文件的 pose clip（poseMotionToVRMAnimation → createVRMAnimationClip）
 */
const clipCache = new Map<string, THREE.AnimationClip>()

/** 获取 clip 缓存（vrm-fbx.ts / vrm-vrma.ts 使用） */
export function getClipCache(): Map<string, THREE.AnimationClip> {
  return clipCache
}

/** 清空 clip 缓存（切换模型时调用，clip 绑定到特定 VRM 骨骼） */
export function clearClipCache(): void {
  clipCache.clear()
}

/**
 * 在 VRM 上播放 clip（AnimationMixer 驱动，支持 fade in/out）。
 *
 * 一次性动画播完保持末帧（clampWhenFinished），循环动画重复播放。
 */
export function playClip(
  mixer: THREE.AnimationMixer,
  currentAction: THREE.AnimationAction | null,
  clip: THREE.AnimationClip,
  loop: boolean,
  fadeTime = 0.3,
): THREE.AnimationAction {
  if (currentAction) {
    currentAction.fadeOut(fadeTime)
  }
  const action = mixer.clipAction(clip)
  action.setLoop(loop ? THREE.LoopRepeat : THREE.LoopOnce, 1)
  action.clampWhenFinished = true
  action.reset().fadeIn(fadeTime).play()
  return action
}

// =====================================================================
//  随机待机小动作调度器
// =====================================================================

/** 随机待机小动作间隔范围（秒）：避免过于频繁打扰，也避免长期僵住 */
const IDLE_MOTION_INTERVAL_MIN = 12
const IDLE_MOTION_INTERVAL_MAX = 30

/** 随机生成下次待机小动作间隔（秒） */
function randomIdleMotionInterval(): number {
  return IDLE_MOTION_INTERVAL_MIN + Math.random() * (IDLE_MOTION_INTERVAL_MAX - IDLE_MOTION_INTERVAL_MIN)
}

/**
 * 待机小动作清单（idle_ 前缀，vrm-pose.ts 中定义）。
 * 仅调度器内部使用：不进后端 VRM_BUILTIN_MOTIONS 能力清单，不对用户/AI 暴露。
 */
const IDLE_MOTION_NAMES = Object.keys(MOTION_LIBRARY).filter((n) => n.startsWith('idle_'))

/**
 * 随机待机小动作调度器（每帧调用）。
 *
 * 无动作播放时倒计时，到 0 随机播放一个 idle_ 前缀小动作（vrm-pose.ts）。
 * 任何动作播放期间（含 fade out）持续重置倒计时，保证：
 *  - 刚播完动作不会立刻又动（间隔重新计）
 *  - 小动作被用户动作打断后不恢复（isIdle 不压栈，播完用户动作直接回待机）
 */
function updateIdleMotionScheduler(handle: VrmSceneHandle, delta: number): void {
  // 有动作播放（含 fade out 中）：重置倒计时，不调度
  if (handle.currentMotion !== null) {
    handle.nextIdleMotionIn = randomIdleMotionInterval()
    return
  }
  handle.nextIdleMotionIn -= delta
  if (handle.nextIdleMotionIn > 0) return
  handle.nextIdleMotionIn = randomIdleMotionInterval()
  if (IDLE_MOTION_NAMES.length === 0) return
  // 随机选一个 idle 小动作（不经压栈路径，栈本来就是空的）
  const name = IDLE_MOTION_NAMES[Math.floor(Math.random() * IDLE_MOTION_NAMES.length)]
  playVrmPoseMotionInternal(handle, name, 0, true)
}

/**
 * 动作时长计时 + 栈恢复状态机（每帧在 mixer update 之前调用）。
 *
 * 职责：
 *  1. 累加当前动作的 elapsed
 *  2. 检测时长超限 → 启动 fade out
 *  3. 检测 fade out 完成 → 重置骨骼 + 弹栈恢复上一个动作（或回待机）
 */
function updateMotionStateMachine(handle: VrmSceneHandle, delta: number): void {
  const meta = handle.currentMotion
  if (!meta) return

  if (meta.fadingOut) {
    meta.fadeOutElapsed += delta
    if (meta.fadeOutElapsed >= FADE_OUT_TIME) {
      if (handle.currentClipAction) {
        handle.currentClipAction.stop()
        handle.currentClipAction = null
      }
      if (handle.vrm?.humanoid) {
        handle.vrm.humanoid.resetNormalizedPose()
      }
      restoreFromStack(handle)
    }
    return
  }

  meta.elapsed += delta
  if (meta.duration > 0 && meta.elapsed >= meta.duration) {
    meta.fadingOut = true
    meta.fadeOutElapsed = 0
    if (handle.currentClipAction) {
      handle.currentClipAction.fadeOut(FADE_OUT_TIME)
    }
  }
}

/**
 * 从动作栈恢复上一个被中断的动作。
 *
 * 弹栈后：
 *  - 栈非空：恢复栈顶动作（从头播放，剩余时长 = duration - elapsed）
 *  - 栈空：清空 currentMotion，回待机（idle 的 applyBasePose 接管）
 */
function restoreFromStack(handle: VrmSceneHandle): void {
  handle.currentMotion = null
  const entry = handle.motionStack.pop()
  if (!entry) return

  const remaining = Math.max(0.5, entry.duration - entry.elapsed)
  if (entry.source === 'file') {
    void playVrmClipMotionInternal(handle, entry.name, entry.loop, remaining)
  } else {
    playVrmPoseMotionInternal(handle, entry.name, remaining)
  }
}

/**
 * 把当前动作压栈（被新动作中断时调用）。
 * 若当前动作正在 fade out，不压栈。
 */
function pushCurrentToStack(handle: VrmSceneHandle): void {
  const meta = handle.currentMotion
  // 待机小动作（isIdle）被中断时不压栈：播完新动作直接回待机，不恢复小动作
  if (!meta || meta.fadingOut || meta.isIdle) return
  handle.motionStack.push({
    name: meta.name,
    elapsed: meta.elapsed,
    duration: meta.duration,
    loop: meta.loop,
    source: meta.source,
  })
  while (handle.motionStack.length > 3) {
    handle.motionStack.shift()
  }
}

/**
 * 播放程序化动作（vrm-pose.ts 定义的 wave/nod/shakehead 等）。
 *
 * 把 MotionDef 转 VRMAnimation → createVRMAnimationClip → AnimationMixer，
 * 与 FBX/VRMA 走完全相同的管线，由 pixiv 库统一处理坐标系镜像。
 *
 * @param handle 场景句柄
 * @param motionName 动作名
 * @param duration 最大时长（秒）。0 = 用动作定义的 duration；>0 = 限时
 * @param restorePolicy 0=恢复先前动作（压栈），1=回待机（清栈）
 */
export function playVrmMotion(
  handle: VrmSceneHandle,
  motionName: string,
  duration = 0,
  restorePolicy = 0,
): boolean {
  if (restorePolicy === 0) {
    pushCurrentToStack(handle)
  } else {
    handle.motionStack = []
  }
  return playVrmPoseMotionInternal(handle, motionName, duration)
}

/** pose 动作播放内部实现（不处理压栈）。isIdle 标记待机小动作（被中断不压栈恢复） */
function playVrmPoseMotionInternal(
  handle: VrmSceneHandle,
  motionName: string,
  duration: number,
  isIdle = false,
): boolean {
  if (!handle.vrm) return false

  const def = MOTION_LIBRARY[motionName]
  if (!def) {
    console.warn(`[VRM] 未知 pose 动作: ${motionName}`)
    return false
  }

  try {
    const cacheKey = `pose:${motionName}`
    let clip = clipCache.get(cacheKey)
    if (!clip) {
      const vrmAnimation = poseMotionToVRMAnimation(def)
      clip = createVRMAnimationClip(vrmAnimation, handle.vrm)
      clip.name = motionName
      clipCache.set(cacheKey, clip)
    }

    if (!handle.mixer) {
      handle.mixer = new THREE.AnimationMixer(handle.vrm.scene)
    }

    handle.expressionTransitions.clear()
    handle.currentClipAction = playClip(
      handle.mixer,
      handle.currentClipAction,
      clip,
      def.loop,
    )

    const effectiveDuration = duration > 0
      ? duration
      : (def.loop ? 0 : def.duration)

    handle.currentMotion = {
      name: motionName,
      elapsed: 0,
      duration: effectiveDuration,
      loop: def.loop,
      source: 'pose',
      fadingOut: false,
      fadeOutElapsed: 0,
      isIdle,
    }
    return true
  } catch (e) {
    console.error(`[VRM] 播放 pose 动作失败 ${motionName}:`, e)
    return false
  }
}

/**
 * 播放 clip 动画（FBX/VRMA 文件）。
 *
 * @param handle 场景句柄
 * @param motionName 动画名（对应 resources/pet/animations/<name>.fbx|.vrma）
 * @param loop 是否循环
 * @param duration 最大时长（秒）。0 = 用 clip 自身时长或无限循环；>0 = 限时
 * @param restorePolicy 0=恢复先前动作（压栈），1=回待机（清栈）
 */
export async function playVrmClipMotion(
  handle: VrmSceneHandle,
  motionName: string,
  loop: boolean,
  duration = 0,
  restorePolicy = 0,
): Promise<boolean> {
  if (restorePolicy === 0) {
    pushCurrentToStack(handle)
  } else {
    handle.motionStack = []
  }
  return playVrmClipMotionInternal(handle, motionName, loop, duration)
}

/** file clip 播放内部实现（不处理压栈） */
async function playVrmClipMotionInternal(
  handle: VrmSceneHandle,
  motionName: string,
  loop: boolean,
  duration: number,
): Promise<boolean> {
  if (!handle.vrm) return false

  try {
    const { invoke } = await import('@tauri-apps/api/core')
    const { convertFileSrc } = await import('@tauri-apps/api/core')
    const absPath: string = await invoke('get_animation_path', { name: motionName })
    const url = convertFileSrc(absPath)

    const ext = absPath.toLowerCase().split('.').pop() ?? ''
    const clip = ext === 'vrma'
      ? await loadVrmaClip(handle.vrm, url, motionName)
      : await loadMixamoClip(handle.vrm, url, motionName)

    if (!handle.mixer) {
      handle.mixer = new THREE.AnimationMixer(handle.vrm.scene)
    }

    handle.expressionTransitions.clear()
    handle.currentClipAction = playClip(
      handle.mixer,
      handle.currentClipAction,
      clip,
      loop,
    )

    const effectiveDuration = duration > 0
      ? duration
      : (loop ? 0 : clip.duration)

    handle.currentMotion = {
      name: motionName,
      elapsed: 0,
      duration: effectiveDuration,
      loop,
      source: 'file',
      fadingOut: false,
      fadeOutElapsed: 0,
      isIdle: false,
    }
    return true
  } catch (e) {
    console.error(`[VRM] 播放 clip 动画失败 ${motionName}:`, e)
    return false
  }
}

/** 停止当前所有动作并清空栈（立即回待机） */
export function stopVrmMotion(handle: VrmSceneHandle): void {
  handle.motionStack = []
  handle.currentMotion = null
  if (handle.currentClipAction) {
    handle.currentClipAction.fadeOut(0.2)
    handle.currentClipAction = null
  }
  if (handle.vrm?.humanoid) {
    handle.vrm.humanoid.resetNormalizedPose()
  }
}

/**
 * 释放 VRM 模型资源（委托模型层）。
 * 切换模型时调用。
 */
export function disposeVrm(vrm: VRM): void {
  disposeVrmModel(vrm)
  clearClipCache()
}

// =====================================================================
//  鼠标穿透：raycast 精确命中检测（替代旧 AABB 包围盒方案）
// =====================================================================

/** 复用的射线检测器（避免每次分配） */
const hoverRaycaster = new THREE.Raycaster()
/** 复用的 NDC 向量 */
const hoverNdc = new THREE.Vector2()

/** boundingSphere 上次刷新时间戳（同帧多次 hitTest 只刷新一次，见下） */
let lastSphereInvalidateAt = 0

/**
 * 让 SkinnedMesh 的 boundingSphere 缓存失效（raycast 时按当前姿态重算）。
 *
 * 为什么需要：three.js 的 SkinnedMesh.raycast 先用 boundingSphere 快速剔除，
 * 而 sphere 只在首次 raycast 时计算并缓存（null 才重算）。待机姿态算的 sphere
 * 偏小（手臂下垂），动作中手臂举到 sphere 外时射线会被错误剔除 → hover 漏检。
 * 置 null 后 raycast 内部 computeBoundingSphere() 会按当前骨骼姿态重算。
 *
 * 性能：全顶点 applyBoneTransform 约 0.5-1ms（3 万顶点模型）。同帧去重：
 * Pet.vue 的多点采样在同一微任务内连续调用多次 hitTest，只刷新一次。
 */
function invalidateRaycastSpheres(vrm: VRM): void {
  const now = performance.now()
  if (now - lastSphereInvalidateAt < 15) return
  lastSphereInvalidateAt = now
  vrm.scene.traverse((obj) => {
    const sm = obj as THREE.SkinnedMesh
    if (sm.isSkinnedMesh) {
      // three r185 类型声明 boundingSphere 非空，但运行时 raycast 以 null 触发重算
      //（SkinnedMesh.raycast: if (boundingSphere === null) computeBoundingSphere()）
      ;(sm as { boundingSphere: THREE.Sphere | null }).boundingSphere = null
    }
  })
}

/**
 * 射线检测鼠标是否悬停在 VRM 模型 mesh 上（三角形级精确）。
 *
 * 替代旧 AABB 包围盒方案：旧方案上报模型矩形，矩形内空白区域（手臂两侧、
 * 头与肩之间）也被判为"在模型上"→ 空白处不穿透。raycast 逐三角形精确命中，
 * 空白处恢复穿透。
 *
 * 性能：SkinnedMesh.raycast 先测 boundingSphere 快速剔除，只有射线真正穿过
 * mesh 时才逐三角形测试。~60Hz 调用对几万顶点模型开销可忽略。
 *
 * @param handle 场景句柄
 * @param ndcX 鼠标 NDC 坐标 x（[-1, 1]，相对 canvas）
 * @param ndcY 鼠标 NDC 坐标 y（[-1, 1]，相对 canvas）
 * @returns true = 命中模型任意 mesh
 */
export function hitTestVrmModel(handle: VrmSceneHandle, ndcX: number, ndcY: number): boolean {
  const vrm = handle.vrm
  if (!vrm) return false
  invalidateRaycastSpheres(vrm)
  hoverNdc.set(ndcX, ndcY)
  hoverRaycaster.setFromCamera(hoverNdc, handle.camera)
  return hoverRaycaster.intersectObject(vrm.scene, true).length > 0
}

/**
 * 销毁 VRM 渲染场景。
 * 停止渲染循环 + 释放模型资源 + 释放渲染器。
 */
export function destroyVrmScene(handle: VrmSceneHandle): void {
  if (handle.rafId !== null) {
    cancelAnimationFrame(handle.rafId)
    handle.rafId = null
  }
  if (handle.vrm) {
    disposeVrmModel(handle.vrm)
    handle.scene.remove(handle.vrm.scene)
    handle.vrm = null
  }
  handle.renderer.dispose()
}
