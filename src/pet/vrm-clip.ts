/**
 * VRM 动画 Clip 系统：加载 .fbx（Mixamo）和 .vrma（VRM Animation）并 retarget 到 VRM humanoid。
 *
 * 两种动画来源：
 *  - Mixamo FBX：含一套 mixamorigXXX 骨骼 + AnimationClip（旋转/位置轨道），
 *    需按骨骼名手动 retarget 到 VRM humanoid（MIXAMO_TO_VRM_BONE_MAP）
 *  - VRM Animation (.vrma)：pixiv 官方 VRM 动画格式，骨骼命名已与 VRM humanoid 对齐，
 *    用 VRMAnimationLoaderPlugin + createVRMAnimationClip 自动生成 clip，无需手动 retarget
 *
 * 两种来源最终都生成 THREE.AnimationClip，由 AnimationMixer 在 VRM.scene 上播放。
 *
 * 与程序化动作系统（vrm-pose.ts）的协作：
 *  - clip 播放时通过 AnimationMixer 全权控制 humanoid 骨骼旋转
 *  - 程序化系统（呼吸 scale / 眨眼 / 表情）不与旋转冲突，可并存
 *  - pose 系统的 motionPlayer 在 clip 播放时应被停止，避免两者打架
 */

import * as THREE from 'three'
import { GLTFLoader } from 'three/examples/jsm/loaders/GLTFLoader.js'
import { FBXLoader } from 'three/examples/jsm/loaders/FBXLoader.js'
import { VRMAnimationLoaderPlugin, type VRMAnimation } from '@pixiv/three-vrm-animation'
import { createVRMAnimationClip } from '@pixiv/three-vrm-animation'
import type { VRM } from '@pixiv/three-vrm'

/**
 * Mixamo 骨骼名 → VRM humanoid 骨骼名映射表。
 *
 * Mixamo 骨骼统一以 "mixamorig" 前缀命名，VRM 用驼峰式 humanoid 骨名。
 * 此表覆盖全身主要骨骼（不含手指，桌面宠物不需要手指动画）。
 */
const MIXAMO_TO_VRM_BONE_MAP: Record<string, string> = {
  // 躯干
  mixamorigHips: 'hips',
  mixamorigSpine: 'spine',
  mixamorigSpine1: 'chest',
  mixamorigSpine2: 'upperChest',
  mixamorigNeck: 'neck',
  mixamorigHead: 'head',
  // 左臂（Mixamo 的 Left 是角色自身的左，即屏幕右侧）
  mixamorigLeftShoulder: 'leftShoulder',
  mixamorigLeftArm: 'leftUpperArm',
  mixamorigLeftForeArm: 'leftLowerArm',
  mixamorigLeftHand: 'leftHand',
  // 右臂
  mixamorigRightShoulder: 'rightShoulder',
  mixamorigRightArm: 'rightUpperArm',
  mixamorigRightForeArm: 'rightLowerArm',
  mixamorigRightHand: 'rightHand',
  // 左腿
  mixamorigLeftUpLeg: 'leftUpperLeg',
  mixamorigLeftLeg: 'leftLowerLeg',
  mixamorigLeftFoot: 'leftFoot',
  mixamorigLeftToeBase: 'leftToes',
  // 右腿
  mixamorigRightUpLeg: 'rightUpperLeg',
  mixamorigRightLeg: 'rightLowerLeg',
  mixamorigRightFoot: 'rightFoot',
  mixamorigRightToeBase: 'rightToes',
}

/**
 * retarget Mixamo FBX 动画到 VRM。
 *
 * 流程：
 *  1. 从 FBX 提取 AnimationClip（Mixamo 默认 clip 名 "mixamo.com" 或 "Take 001"）
 *  2. 遍历 clip 的每个轨道，把 mixamorigXXX 轨道名转成 VRM 骨骼轨道名
 *  3. 过滤掉 hips 的 position 轨道（避免角色走动位移，桌面宠物原地动作）
 *  4. 保留所有 quaternion 旋转轨道（核心动画数据）
 *  5. 返回新 clip，可喂给 AnimationMixer.clipAction()
 *
 * @param fbx FBXLoader 加载结果（THREE.Group，含 .animations 数组）
 * @param vrm 目标 VRM 模型
 * @param name 新 clip 的名字（便于调试）
 * @returns retarget 后的 AnimationClip，失败返回 null
 */
export function retargetMixamoClip(
  fbx: THREE.Group,
  _vrm: VRM,
  name: string,
): THREE.AnimationClip | null {
  if (!fbx.animations || fbx.animations.length === 0) {
    console.warn(`[VRM-Clip] FBX 不含动画数据: ${name}`)
    return null
  }

  // Mixamo 导出的 FBX 通常只有一个 clip，名为 "mixamo.com" 或 "Take 001"
  const sourceClip = fbx.animations[0]
  const tracks: THREE.KeyframeTrack[] = []

  for (const track of sourceClip.tracks) {
    // 轨道名格式：<boneName>.<property>，如 "mixamorigHips.quaternion"
    const dotIdx = track.name.lastIndexOf('.')
    if (dotIdx < 0) continue
    const boneName = track.name.substring(0, dotIdx)
    const property = track.name.substring(dotIdx + 1) // quaternion / position / scale

    const vrmBone = MIXAMO_TO_VRM_BONE_MAP[boneName]
    if (!vrmBone) continue // 未映射的骨骼（手指等）直接跳过

    // 丢弃 hips 的 position 轨道，避免角色整体位移
    if (vrmBone === 'hips' && property === 'position') continue

    // 重新构造成 VRM humanoid 骨骼的轨道名
    // three-vrm 的 normalized bone 节点名就是骨骼名本身（如 "leftUpperArm"）
    const newName = `${vrmBone}.${property}`
    // 复制轨道数据（times + values + interpolation）
    const newTrack = track.clone()
    newTrack.name = newName
    tracks.push(newTrack)
  }

  if (tracks.length === 0) {
    console.warn(`[VRM-Clip] retarget 后无有效轨道: ${name}`)
    return null
  }

  const clip = new THREE.AnimationClip(name, sourceClip.duration, tracks)
  console.log(`[VRM-Clip] retargeted ${name}: ${tracks.length} tracks, ${clip.duration.toFixed(2)}s`)
  return clip
}

/** clip 缓存：name → AnimationClip（避免重复加载+retarget） */
const clipCache = new Map<string, THREE.AnimationClip>()

/**
 * 加载 Mixamo FBX 动画并 retarget 到 VRM。
 *
 * @param vrm 目标 VRM 模型
 * @param url FBX 文件 URL（用 convertFileSrc 转换后的 petasset:// URL）
 * @param name 动画名（缓存 key，也是 clip 名）
 * @returns retarget 后的 AnimationClip
 */
export async function loadMixamoClip(
  vrm: VRM,
  url: string,
  name: string,
): Promise<THREE.AnimationClip> {
  const cached = clipCache.get(name)
  if (cached) return cached

  const loader = new FBXLoader()
  const fbx = await loader.loadAsync(url)
  const clip = retargetMixamoClip(fbx, vrm, name)
  if (!clip) {
    throw new Error(`无法 retarget 动画: ${name}`)
  }

  // 释放 FBX 网格资源（只保留 clip 数据）
  fbx.traverse((o) => {
    const mesh = o as THREE.Mesh
    if (mesh.isMesh) {
      mesh.geometry?.dispose()
    }
  })

  clipCache.set(name, clip)
  return clip
}

/**
 * 加载 VRM Animation (.vrma) 并生成 AnimationClip。
 *
 * .vrma 是 pixiv 官方 VRM 动画格式（glTF 容器 + VRMC_vrm_animation 扩展），
 * 骨骼命名已与 VRM humanoid 对齐，无需手动 retarget。
 *
 * 流程：
 *  1. GLTFLoader 注册 VRMAnimationLoaderPlugin，加载 .vrma
 *  2. 从 gltf.userData.vrmAnimation 取出 VRMAnimation 实例
 *  3. createVRMAnimationClip(vrmAnimation, vrm) 生成 AnimationClip
 *
 * @param vrm 目标 VRM 模型
 * @param url .vrma 文件 URL（用 convertFileSrc 转换后的 petasset:// URL）
 * @param name 动画名（缓存 key，也是 clip 名）
 * @returns AnimationClip
 */
export async function loadVrmaClip(
  vrm: VRM,
  url: string,
  name: string,
): Promise<THREE.AnimationClip> {
  const cached = clipCache.get(name)
  if (cached) return cached

  const loader = new GLTFLoader()
  loader.register((parser) => new VRMAnimationLoaderPlugin(parser))

  const gltf = await loader.loadAsync(url)
  const vrmAnimation = gltf.userData.vrmAnimation as VRMAnimation | undefined
  if (!vrmAnimation) {
    throw new Error(`.vrma 文件不包含 VRMAnimation 数据: ${name}`)
  }

  const clip = createVRMAnimationClip(vrmAnimation, vrm)
  // clip.name 默认可能为空，统一设置为传入的 name 便于调试
  clip.name = name

  // 释放 gltf 场景资源（只保留 clip 数据）
  gltf.scene?.traverse((o) => {
    const mesh = o as THREE.Mesh
    if (mesh.isMesh) {
      mesh.geometry?.dispose()
    }
  })

  clipCache.set(name, clip)
  console.log(`[VRM-Clip] loaded VRMA ${name}: ${clip.tracks.length} tracks, ${clip.duration.toFixed(2)}s`)
  return clip
}

/**
 * 在 VRM 上播放 clip。
 *
 * 用 AnimationMixer 驱动，支持 fade in/out 平滑切换。
 * 一次性动画播完保持末帧（clampWhenFinished），循环动画重复播放。
 *
 * @param mixer AnimationMixer（绑定到 vrm.scene）
 * @param currentAction 当前正在播放的 action（用于 fade out，可为 null）
 * @param clip 要播放的 clip
 * @param loop 是否循环
 * @param fadeTime 淡入淡出时间（秒）
 * @returns 新的 AnimationAction
 */
export function playClip(
  mixer: THREE.AnimationMixer,
  currentAction: THREE.AnimationAction | null,
  clip: THREE.AnimationClip,
  loop: boolean,
  fadeTime = 0.3,
): THREE.AnimationAction {
  // fade out 旧动作
  if (currentAction) {
    currentAction.fadeOut(fadeTime)
  }

  const action = mixer.clipAction(clip)
  action.setLoop(loop ? THREE.LoopRepeat : THREE.LoopOnce, 1)
  action.clampWhenFinished = true // 一次性动画播完保持末帧，不跳回 T-pose
  action.reset().fadeIn(fadeTime).play()
  return action
}

/** 清空 clip 缓存（切换模型时调用，因为 clip 绑定到特定 VRM 骨骼） */
export function clearClipCache(): void {
  clipCache.clear()
}
