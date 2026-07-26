/**
 * VRM 3D 渲染 SDK 封装
 *
 * 基于 Three.js + @pixiv/three-vrm，替代 Live2D（PixiJS + pixi-live2d-display）。
 * 相比 Live2D 方案，VRM 的优势：
 *  - SpringBone 头发/裙摆物理自动生效（零开发）
 *  - LookAt 视线追踪自动看向目标（零开发）
 *  - BlendShape 标准表情预设（happy/angry/sad/relaxed/surprised/aa/ih/ou/ee/oh/blink...）
 *  - 全 MIT 许可，无 Live2D Cubism Core 专有授权风险
 *
 * 封装内容：
 *  1. createVrmScene(canvas) — 创建 Three.js Scene/Camera/Renderer（透明背景）
 *  2. loadVrmModel(url) — 用 GLTFLoader + VRMLoaderPlugin 加载 .vrm
 *  3. setLookAt(vrm, x, y) — 视线追踪目标
 *  4. setExpression(vrm, name, weight) — 表情驱动
 *  5. measureBounds(vrm) — 测量模型包围盒（用于窗口尺寸计算）
 */

import * as THREE from 'three'
import { GLTFLoader } from 'three/examples/jsm/loaders/GLTFLoader.js'
import { VRMLoaderPlugin, type VRM } from '@pixiv/three-vrm'
import {
  createMotionPlayer,
  updateMotionPlayer,
  playMotion as playPoseMotion,
  stopMotion as stopPoseMotion,
  type MotionPlayerState,
} from './vrm-pose'
import { loadMixamoClip, loadVrmaClip, playClip, clearClipCache } from './vrm-clip'

/**
 * VRM 渲染场景句柄。
 *
 * 持有 Three.js 的 Scene/Camera/Renderer 和时钟，
 * 以及渲染循环控制。VRM 模型通过 loadVrmModel 加载后挂到 scene 上。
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
  /** 表情渐变状态机（内部使用，记录每个表情的目标权重和当前权重） */
  expressionTransitions: Map<string, { current: number; target: number; speed: number }>
  /** 用户手动旋转偏移（弧度）：X=俯仰, Y=偏航。idle 动画叠加在此之上。 */
  userRotation: { x: number; y: number }
  /**
   * 模型基础 Y 旋转偏移（弧度）。
   * VRM 0.x 模型默认朝 -Z（glTF 约定），相机在 +Z 时看到背面。
   * 设置 Math.PI 让模型正面朝向 +Z 的相机，且不翻转骨骼局部坐标系
   * （Mixamo 动作基于骨骼局部旋转，scene 根节点旋转不影响动作左右/前后）。
   */
  modelBaseRotationY: number
  /** 程序化动作播放器（vrm-pose.ts 管理，用于无 clip 时的微动作） */
  motionPlayer: MotionPlayerState
  /** AnimationMixer（播放 clip 动画用，clip 优先于 motionPlayer） */
  mixer: THREE.AnimationMixer | null
  /** 当前正在播放的 clip action（用于 fade out 切换） */
  currentClipAction: THREE.AnimationAction | null
}

/** 自动眨眼状态机 */
interface BlinkState {
  /** 距离下次眨眼的倒计时（秒） */
  nextBlinkIn: number
  /** 当前眨眼动画进度（0=未眨，0~1=闭眼中，1=完全闭眼） */
  blinkProgress: number
  /** 是否正在眨眼 */
  isBlinking: boolean
}

/** 眨眼间隔范围（秒） */
const BLINK_INTERVAL_MIN = 2.0
const BLINK_INTERVAL_MAX = 4.5
/** 一次眨眼的总时长（秒），闭眼+睁眼各半 */
const BLINK_DURATION = 0.18

/** 呼吸 + 摇摆动画的累计时间（秒） */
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
  // 相机放在 +Z 轴上看向原点（-Z 方向）。
  // VRM 0.x 模型默认朝 -Z（glTF 约定），直接看会看到背面。
  // 解决方案：不移动相机，而是在 loadVrmModel 时给 vrm.scene 加 Math.PI 旋转，
  // 让模型正面翻向 +Z。scene 根节点旋转不改变骨骼局部坐标系，Mixamo 动作不受影响。
  const camera = new THREE.PerspectiveCamera(30, width / height, 0.1, 20)
  camera.position.set(0, 1.35, 2.2)
  camera.lookAt(0, 1.35, 0)

  // 透明背景渲染器
  // alpha:true 启用透明背景，premultipliedAlpha:false 配合 Tauri 透明窗口
  const renderer = new THREE.WebGLRenderer({
    canvas,
    alpha: true,
    antialias: true,
    premultipliedAlpha: false,
  })
  renderer.setPixelRatio(window.devicePixelRatio)
  renderer.setSize(width, height, false)
  renderer.outputColorSpace = THREE.SRGBColorSpace

  // 灯光：主方向光 + 环境光，保证模型可见
  // 方向光从右上前照射，强度 1.0
  const dirLight = new THREE.DirectionalLight(0xffffff, 1.0)
  dirLight.position.set(1, 1.5, 1).normalize()
  scene.add(dirLight)
  // 环境光填充阴影，强度 0.6
  const ambLight = new THREE.AmbientLight(0xffffff, 0.6)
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
    userRotation: { x: 0, y: 0 },
    // VRM 0.x 默认朝 -Z，相机在 +Z 看到背面 → 加 180° 偏移让模型正面朝向相机
    modelBaseRotationY: Math.PI,
    motionPlayer: createMotionPlayer(),
    mixer: null,
    currentClipAction: null,
  }

  // 启动渲染循环
  const animate = () => {
    handle.rafId = requestAnimationFrame(animate)
    try {
      // 限制 delta 最大值 0.1 秒
      const delta = Math.min(clock.getDelta(), 0.1)
      // VRM 更新
      if (handle.vrm) {
        idleAnimTime += delta

        // 1. clip 动画（Mixamo retarget）优先：mixer.update 会写入骨骼旋转
        //    若 clip 正在播放，跳过程序化 motionPlayer，避免两者打架
        const clipActive = handle.currentClipAction !== null && handle.currentClipAction.isRunning()
        if (handle.mixer) {
          handle.mixer.update(delta)
        }
        if (!clipActive) {
          // 2. 程序化动作播放器：应用基础姿态（手臂下垂）+ 当前动作叠加
          updateMotionPlayer(handle.motionPlayer, handle.vrm, delta, idleAnimTime)
        }
        // 3. idle 微动画：呼吸 + 身体微摆 + 头部微摆
        //    clip 播放时呼吸仍叠加（scale 不冲突），头部微摆只在无动作时应用
        updateIdleAnimation(handle, delta, clipActive)
        // 4. 眨眼 + 表情渐变
        updateBlink(handle, delta)
        updateExpressionTransitions(handle, delta)
        // 5. 动作播放期间禁用 LookAt，防止 vrm.update() 内部覆盖 head 骨骼旋转
        const lookAt = handle.vrm.lookAt
        const motionActive = clipActive
          || (handle.motionPlayer.current !== null && handle.motionPlayer.weight > 0.1)
        if (lookAt) {
          lookAt.autoUpdate = !motionActive
        }
        // 6. VRM 内部更新（SpringBone 物理 + LookAt + Expression 插值）
        handle.vrm.update(delta)
      }
      // 外部每帧回调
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
 * 更新待机微动画：呼吸 + 身体微摇摆。
 *
 * 与 pose/clip 系统的协作：
 *  - 呼吸（chest scale.y）：不冲突，始终应用
 *  - 身体摇摆（scene.rotation）：clip 播放时停止（clip 控制骨骼，scene 微摆会干扰）
 *  - 头部微摆（head rotation）：只在无动作时应用
 *
 * 用户手动旋转（userRotation）叠加在 base rotation 之上，不被 idle 覆盖。
 */
function updateIdleAnimation(handle: VrmSceneHandle, _delta: number, clipActive = false): void {
  const vrm = handle.vrm
  if (!vrm?.humanoid) return
  const t = idleAnimTime

  // 1. 呼吸：upperChest 或 chest 的 scale.y 微调（与 pose/clip 不冲突，不改 scale）
  const breathBone = vrm.humanoid.getNormalizedBoneNode('upperChest')
    ?? vrm.humanoid.getNormalizedBoneNode('chest')
    ?? vrm.humanoid.getNormalizedBoneNode('spine')
  if (breathBone) {
    const breathScale = 1.0 + Math.sin(t * Math.PI * 2 / 4.0) * 0.025
    breathBone.scale.y = breathScale
  }

  // 2. 身体微摇摆 + 用户旋转叠加（scene 级别）
  //    始终保留 modelBaseRotationY 基础偏移，确保模型正面朝向相机。
  //    clip 播放时停止微摆（clip 控制骨骼，scene 旋转会干扰动画观感）
  const baseY = handle.modelBaseRotationY
  if (clipActive) {
    vrm.scene.rotation.y = baseY + handle.userRotation.y
    vrm.scene.rotation.x = handle.userRotation.x
    vrm.scene.rotation.z = 0
  } else {
    const swayRot = Math.sin(t * Math.PI * 2 / 6.0) * 0.015
    vrm.scene.rotation.y = baseY + handle.userRotation.y + swayRot
    vrm.scene.rotation.x = handle.userRotation.x
    vrm.scene.rotation.z = Math.sin(t * Math.PI * 2 / 7.0) * 0.01
  }

  // 3. 头部微摆：只在无动作时应用（动作期间 head 由 pose/clip 系统控制）
  if (!clipActive && !handle.motionPlayer.current) {
    const headBone = vrm.humanoid.getNormalizedBoneNode('head')
    if (headBone) {
      headBone.rotation.y = Math.sin(t * Math.PI * 2 / 8.0) * 0.03
      headBone.rotation.x = Math.sin(t * Math.PI * 2 / 11.0) * 0.015
    }
  }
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
      // 眨眼结束
      st.isBlinking = false
      st.blinkProgress = 0
      st.nextBlinkIn = randomBlinkInterval()
      vrm.expressionManager.setValue('blink', 0)
    } else {
      // sin 曲线：0→1→0，闭眼在 progress=0.5 时达到最大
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
    // 指数衰减：current += (target - current) * (1 - exp(-speed * delta))
    const factor = 1 - Math.exp(-tr.speed * delta)
    tr.current += (tr.target - tr.current) * factor
    vrm.expressionManager.setValue(name, tr.current)
    // 已到达目标且目标为 0 时清理，避免 Map 无限增长
    if (tr.target === 0 && Math.abs(tr.current) < 0.001) {
      entries.delete(name)
    }
  }
}

/**
 * 加载 VRM 模型。
 *
 * 使用 GLTFLoader + VRMLoaderPlugin，支持 VRM 0.x 和 1.0。
 * 加载后挂到 scene 上，更新 handle.vrm。
 *
 * @param handle 场景句柄
 * @param url .vrm 文件 URL（可用 convertFileSrc 或 petasset:// 协议）
 * @returns 加载的 VRM 实例
 */
export async function loadVrmModel(handle: VrmSceneHandle, url: string): Promise<VRM> {
  const loader = new GLTFLoader()
  loader.register((parser) => new VRMLoaderPlugin(parser))

  const gltf = await loader.loadAsync(url)
  const vrm = gltf.userData.vrm as VRM
  if (!vrm) {
    throw new Error('GLTF 文件不包含 VRM 数据')
  }

  // 清除旧模型
  if (handle.vrm) {
    handle.scene.remove(handle.vrm.scene)
    // 释放旧模型资源（几何体/材质/纹理）
    disposeVrm(handle.vrm)
  }

  handle.scene.add(vrm.scene)
  handle.vrm = vrm

  // 应用基础 Y 旋转偏移：VRM 0.x 默认朝 -Z，加 Math.PI 让正面朝向 +Z 的相机。
  // 只旋转 scene 根节点，不触碰骨骼局部旋转，Mixamo 动作左右/前后不变。
  vrm.scene.rotation.y = handle.modelBaseRotationY

  // 初始化 VRM：调用 update(0) 让 SpringBone / LookAt / Expression 进入稳定初始状态。
  vrm.update(0)

  // 调试：打印模型朝向信息（包围盒 + head 骨骼世界坐标 + 相机位置）
  debugModelOrientation(vrm)

  return vrm
}

/**
 * 调试模型朝向：打印包围盒、head 骨骼位置、面部法线方向。
 *
 * 通过 head 骨骼的 Z 坐标判断面朝方向：
 *  - 若 head 在模型前侧（Z 较大），说明模型面朝 +Z
 *  - 若 head 在模型后侧（Z 较小），说明模型面朝 -Z
 */
function debugModelOrientation(vrm: VRM): void {
  const box = new THREE.Box3().setFromObject(vrm.scene)
  const size = new THREE.Vector3()
  box.getSize(size)
  const center = new THREE.Vector3()
  box.getCenter(center)
  console.log('[VRM-Debug] 模型包围盒:', {
    min: { x: box.min.x.toFixed(3), y: box.min.y.toFixed(3), z: box.min.z.toFixed(3) },
    max: { x: box.max.x.toFixed(3), y: box.max.y.toFixed(3), z: box.max.z.toFixed(3) },
    size: { x: size.x.toFixed(3), y: size.y.toFixed(3), z: size.z.toFixed(3) },
    center: { x: center.x.toFixed(3), y: center.y.toFixed(3), z: center.z.toFixed(3) },
  })

  // head 骨骼的世界坐标
  const headBone = vrm.humanoid?.getNormalizedBoneNode('head')
  if (headBone) {
    const headWorld = new THREE.Vector3()
    headBone.getWorldPosition(headWorld)
    console.log('[VRM-Debug] head 骨骼世界坐标:', {
      x: headWorld.x.toFixed(3), y: headWorld.y.toFixed(3), z: headWorld.z.toFixed(3),
    })
  }

  // leftUpperArm vs rightUpperArm 判断左右
  const leftArm = vrm.humanoid?.getNormalizedBoneNode('leftUpperArm')
  const rightArm = vrm.humanoid?.getNormalizedBoneNode('rightUpperArm')
  if (leftArm && rightArm) {
    const lPos = new THREE.Vector3()
    const rPos = new THREE.Vector3()
    leftArm.getWorldPosition(lPos)
    rightArm.getWorldPosition(rPos)
    console.log('[VRM-Debug] leftUpperArm:', { x: lPos.x.toFixed(3), y: lPos.y.toFixed(3), z: lPos.z.toFixed(3) })
    console.log('[VRM-Debug] rightUpperArm:', { x: rPos.x.toFixed(3), y: rPos.y.toFixed(3), z: rPos.z.toFixed(3) })
  }

  console.log('[VRM-Debug] 相机位置: (0, 1.35, +2.2)，看向 (0, 1.35, 0)')
  console.log('[VRM-Debug] 若 head.z > 0 → 模型面朝 +Z（相机在 +Z 看到正面，无需偏移）')
  console.log('[VRM-Debug] 若 head.z < 0 → 模型面朝 -Z（需要 modelBaseRotationY=Math.PI 翻转）')
}

/**
 * 测量 VRM 模型的轴对齐包围盒（AABB）。
 *
 * 用于计算窗口大小（窗口 = 模型显示尺寸 + 边距）。
 * 遍历所有 SkinnedMeshRenderer 的 boundingBox 合并。
 *
 * @param vrm VRM 实例
 * @returns 包围盒 { min: Vector3, max: Vector3, size: Vector3 }
 */
export function measureVrmBounds(vrm: VRM): {
  min: THREE.Vector3
  max: THREE.Vector3
  size: THREE.Vector3
} {
  const box = new THREE.Box3()
  vrm.scene.traverse((obj) => {
    if (obj.type === 'Mesh' || obj.type === 'SkinnedMesh') {
      const mesh = obj as THREE.Mesh
      const meshBox = new THREE.Box3().setFromObject(mesh)
      box.union(meshBox)
    }
  })
  // 如果模型为空，给个默认值
  if (box.isEmpty()) {
    box.set(new THREE.Vector3(-0.5, 0, -0.5), new THREE.Vector3(0.5, 1.5, 0.5))
  }
  const size = new THREE.Vector3()
  box.getSize(size)
  return { min: box.min, max: box.max, size }
}

/**
 * 视线追踪目标对象（复用单个 Object3D，避免每次 setLookAt 都创建新对象）。
 * three-vrm 的 VRMLookAt.target 要求是 Object3D，不是 Vector3。
 */
let lookAtTarget: THREE.Object3D | null = null

/**
 * 设置 VRM 视线追踪目标。
 *
 * three-vrm 的 VRMLookAt 会自动转动眼球和头部（如果模型支持）。
 * 内部复用同一个 Object3D，仅更新其 position。
 *
 * @param vrm VRM 实例
 * @param x 目标 X 坐标（世界坐标）
 * @param y 目标 Y 坐标（世界坐标）
 * @param z 目标 Z 坐标（世界坐标），默认 0（屏幕平面）
 */
export function setLookAt(vrm: VRM, x: number, y: number, z = 0): void {
  if (!vrm.lookAt) return
  if (!lookAtTarget) {
    lookAtTarget = new THREE.Object3D()
  }
  lookAtTarget.position.set(x, y, z)
  // 首次设置时挂到 scene 根，否则 three-vrm 无法读取世界坐标
  if (!lookAtTarget.parent) {
    vrm.scene.parent?.add(lookAtTarget)
  }
  vrm.lookAt.target = lookAtTarget
}

/**
 * 设置 VRM 表情权重。
 *
 * VRM 1.0 标准表情预设：
 *  - happy / angry / sad / surprised / relaxed
 *  - aa / ih / ou / ee / oh（口型）
 *  - blink / blinkLeft / blinkRight
 *  - lookUp / lookDown / lookLeft / lookRight
 *
 * @param vrm VRM 实例
 * @param name 表情名（见上方预设列表）
 * @param weight 权重 0~1
 */
export function setExpression(vrm: VRM, name: string, weight: number): void {
  if (vrm.expressionManager) {
    vrm.expressionManager.setValue(name, weight)
  }
}

/**
 * 播放程序化动作（通过 motionPlayer 驱动）。
 *
 * 启动新动作时清空 expressionTransitions，防止上一轮 setExpressionWithFade 的
 * 渐变值覆盖新动作的 applyExpression 设置。
 *
 * 注意：若有 clip 动画正在播放，会先停止 clip 再走程序化动作。
 *
 * @param handle 场景句柄
 * @param motionName 动作名（wave/nod/shakehead/happy/shy/thinking/surprised/dance/sit/bow）
 */
export function playVrmMotion(handle: VrmSceneHandle, motionName: string): boolean {
  // 若有 clip 在播，先停止 clip（fade out）
  if (handle.currentClipAction) {
    handle.currentClipAction.fadeOut(0.2)
    handle.currentClipAction = null
  }
  handle.expressionTransitions.clear()
  return playPoseMotion(handle.motionPlayer, motionName)
}

/**
 * 播放 Mixamo clip 动画。
 *
 * 通过 AnimationMixer 驱动，clip 优先于程序化 motionPlayer。
 * 播放 clip 时会停止 motionPlayer，避免两者打架。
 *
 * @param handle 场景句柄
 * @param motionName 动画名（对应 resources/pet/animations/<name>.fbx）
 * @param loop 是否循环
 * @returns 是否成功加载并播放
 */
export async function playVrmClipMotion(
  handle: VrmSceneHandle,
  motionName: string,
  loop: boolean,
): Promise<boolean> {
  if (!handle.vrm) return false

  try {
    // 获取动画文件路径（后端在 resources/pet/animations/ 下查找 .fbx / .vrma）
    const { invoke } = await import('@tauri-apps/api/core')
    const { convertFileSrc } = await import('@tauri-apps/api/core')
    const absPath: string = await invoke('get_animation_path', { name: motionName })
    const url = convertFileSrc(absPath)

    // 根据扩展名选择加载器：
    //  - .vrma：VRM Animation 官方格式，用 VRMAnimationLoaderPlugin 自动对齐 humanoid
    //  - .fbx：Mixamo FBX，需要手动 retarget mixamorigXXX → VRM humanoid 骨骼
    const ext = absPath.toLowerCase().split('.').pop() ?? ''
    const clip = ext === 'vrma'
      ? await loadVrmaClip(handle.vrm, url, motionName)
      : await loadMixamoClip(handle.vrm, url, motionName)

    // 初始化 mixer（首次播放时创建）
    if (!handle.mixer) {
      handle.mixer = new THREE.AnimationMixer(handle.vrm.scene)
    }

    // 停止程序化动作
    stopPoseMotion(handle.motionPlayer)
    handle.expressionTransitions.clear()

    // 播放 clip
    handle.currentClipAction = playClip(
      handle.mixer,
      handle.currentClipAction,
      clip,
      loop,
    )
    return true
  } catch (e) {
    console.error(`[VRM] 播放 clip 动画失败 ${motionName}:`, e)
    return false
  }
}

/** 停止当前所有动作（clip + pose，开始 fade out） */
export function stopVrmMotion(handle: VrmSceneHandle): void {
  if (handle.currentClipAction) {
    handle.currentClipAction.fadeOut(0.2)
    handle.currentClipAction = null
  }
  stopPoseMotion(handle.motionPlayer)
}

/**
 * 带渐变的表情设置（通过场景句柄的 expressionTransitions 驱动）。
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
    // 从当前权重开始渐变（读取 expressionManager 的当前值）
    const current = handle.vrm?.expressionManager?.getValue(name) ?? 0
    handle.expressionTransitions.set(name, { current, target: targetWeight, speed: fadeSpeed })
  }
}

/**
 * 释放 VRM 模型资源。
 *
 * 遍历模型所有 Mesh，释放几何体/材质/纹理，避免内存泄漏。
 * 切换模型时调用。
 */
export function disposeVrm(vrm: VRM): void {
  vrm.scene.traverse((obj) => {
    if (obj.type === 'Mesh' || obj.type === 'SkinnedMesh') {
      const mesh = obj as THREE.Mesh
      mesh.geometry?.dispose()
      const material = mesh.material
      if (Array.isArray(material)) {
        material.forEach((m) => disposeMaterial(m))
      } else if (material) {
        disposeMaterial(material)
      }
    }
  })
  // 清空 clip 缓存：clip 绑定到特定 VRM 骨骼，切换模型后需重新 retarget
  clearClipCache()
}

function disposeMaterial(mat: THREE.Material): void {
  // 释放材质的纹理
  const anyMat = mat as THREE.Material & {
    map?: THREE.Texture | null
    normalMap?: THREE.Texture | null
    roughnessMap?: THREE.Texture | null
    metalnessMap?: THREE.Texture | null
    emissiveMap?: THREE.Texture | null
  }
  for (const tex of [
    anyMat.map,
    anyMat.normalMap,
    anyMat.roughnessMap,
    anyMat.metalnessMap,
    anyMat.emissiveMap,
  ]) {
    tex?.dispose()
  }
  mat.dispose()
}

/**
 * 销毁 VRM 渲染场景。
 *
 * 停止渲染循环 + 释放模型资源 + 释放渲染器。
 */
export function destroyVrmScene(handle: VrmSceneHandle): void {
  if (handle.rafId !== null) {
    cancelAnimationFrame(handle.rafId)
    handle.rafId = null
  }
  if (handle.vrm) {
    disposeVrm(handle.vrm)
    handle.scene.remove(handle.vrm.scene)
    handle.vrm = null
  }
  handle.renderer.dispose()
}
