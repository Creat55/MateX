/**
 * Mixamo FBX 动画加载器。
 *
 * Mixamo 是 Adobe 提供的在线骨骼动画库（https://www.mixamo.com），
 * 下载的 FBX 文件含一套 mixamorigXXX 骨骼 + AnimationClip（旋转/位置轨道）。
 *
 * Retarget 原理（与官方 VRMA _parseAnimation 一致）：
 *  Mixamo 的 rotation 是「相对父骨骼的局部旋转」，不能直接喂给 VRM normalized bone。
 *  需要转换为「相对 T-pose 朝向的 delta 旋转」：
 *    q_result = parentWorldRot_T × q_local × inv(boneWorldRot_T)
 *  其中 parentWorldRot_T / boneWorldRot_T 是 Mixamo T-pose 下的世界旋转。
 *  转换后的 quaternion 存入 VRMAnimation.humanoidTracks.rotation，
 *  再由 createVRMAnimationClip 处理 metaVersion 镜像 + 骨骼名映射。
 *
 * hips 位移同理：从「相对父节点」转换到「世界空间」，并存入 restHipsPosition
 *  供 createVRMAnimationClip 做缩放（target_hipsY / source_hipsY）。
 */

import * as THREE from 'three'
import { FBXLoader } from 'three/examples/jsm/loaders/FBXLoader.js'
import type { VRM, VRMHumanBoneName } from '@pixiv/three-vrm'
import { VRMAnimation, createVRMAnimationClip } from '@pixiv/three-vrm-animation'
import { getClipCache } from './vrm-sdk'

/**
 * Mixamo 骨骼名 → VRM humanoid 骨骼名映射表。
 *
 * Mixamo 骨骼统一以 "mixamorig" 前缀命名，VRM 用驼峰式 humanoid 骨名。
 * 此表覆盖全身主要骨骼（不含手指，桌面宠物不需要手指动画）。
 */
const MIXAMO_TO_VRM_BONE_MAP: Record<string, VRMHumanBoneName> = {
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
 * 把 Mixamo FBX 动画转换成 VRMAnimation 对象。
 *
 * 步骤：
 *  1. 遍历 FBX 骨架，记录每根 Mixamo 骨骼的 T-pose 世界旋转 + 父骨骼世界旋转
 *  2. 遍历 sourceClip 的每个 track：
 *     - quaternion：q_new = parentWorldRot × q_local × inv(boneWorldRot)
 *     - position（仅 hips）：applyMatrix4(parentWorldMatrix) 转世界空间
 *  3. 填入 VRMAnimation.humanoidTracks，返回
 *
 * @param fbx FBXLoader 加载结果
 * @returns VRMAnimation 对象
 */
function buildVrmAnimationFromMixamo(fbx: THREE.Group): VRMAnimation | null {
  if (!fbx.animations || fbx.animations.length === 0) return null

  // 确保世界矩阵已更新（FBX 加载后骨架处于 T-pose/bind pose）
  fbx.updateWorldMatrix(true, true)

  // 建立 Mixamo 骨名 → Object3D 映射
  const mixamoBones: Record<string, THREE.Object3D> = {}
  fbx.traverse((obj) => {
    if (obj.name in MIXAMO_TO_VRM_BONE_MAP) {
      mixamoBones[obj.name] = obj
    }
  })

  // 预计算每根骨骼的 T-pose 世界旋转 + 父骨骼世界旋转
  // 用于 retarget 公式：q_new = parentWorldRot × q_local × inv(boneWorldRot)
  const boneTPoseData: Record<string, {
    worldRot: THREE.Quaternion
    invWorldRot: THREE.Quaternion
    parentWorldRot: THREE.Quaternion
    parentWorldMatrix: THREE.Matrix4
  }> = {}
  for (const [mixamoName] of Object.entries(MIXAMO_TO_VRM_BONE_MAP)) {
    const bone = mixamoBones[mixamoName]
    if (!bone) continue

    const worldRot = new THREE.Quaternion()
    bone.getWorldQuaternion(worldRot)

    // 父骨骼：沿 Object3D 层级向上找最近的 Mixamo 骨骼（或 Armature 根）
    const parentObj = bone.parent
    const parentWorldRot = new THREE.Quaternion()
    const parentWorldMatrix = new THREE.Matrix4()
    if (parentObj) {
      parentObj.getWorldQuaternion(parentWorldRot)
      parentWorldMatrix.copy(parentObj.matrixWorld)
    }

    boneTPoseData[mixamoName] = {
      worldRot: worldRot.clone(),
      invWorldRot: worldRot.clone().invert(),
      parentWorldRot: parentWorldRot.clone(),
      parentWorldMatrix: parentWorldMatrix.clone(),
    }
  }

  // 取 hips 的 T-pose 世界 Y 坐标作为 restHipsPosition
  const restHipsPosition = new THREE.Vector3()
  if (mixamoBones['mixamorigHips']) {
    mixamoBones['mixamorigHips'].getWorldPosition(restHipsPosition)
  }

  const sourceClip = fbx.animations[0]
  const vrmAnimation = new VRMAnimation()
  vrmAnimation.duration = sourceClip.duration
  vrmAnimation.restHipsPosition.copy(restHipsPosition)

  // 临时四元数/向量，避免循环内重复分配
  const tmpQuat = new THREE.Quaternion()
  const tmpVec = new THREE.Vector3()

  for (const track of sourceClip.tracks) {
    const dotIdx = track.name.lastIndexOf('.')
    if (dotIdx < 0) continue
    const boneName = track.name.substring(0, dotIdx)
    const property = track.name.substring(dotIdx + 1)

    const vrmBoneName = MIXAMO_TO_VRM_BONE_MAP[boneName]
    if (!vrmBoneName) continue

    const tposeData = boneTPoseData[boneName]
    if (!tposeData) continue

    if (property === 'quaternion') {
      // Retarget: q_new = parentWorldRot × q_local × inv(boneWorldRot)
      const srcValues = track.values
      const newValues = new Float32Array(srcValues.length)
      for (let i = 0; i < srcValues.length; i += 4) {
        tmpQuat.set(srcValues[i], srcValues[i + 1], srcValues[i + 2], srcValues[i + 3])
        // premultiply(parentWorldRot) → parentWorldRot × q_local
        tmpQuat.premultiply(tposeData.parentWorldRot)
        // multiply(invWorldRot) → × inv(boneWorldRot)
        tmpQuat.multiply(tposeData.invWorldRot)
        newValues[i] = tmpQuat.x
        newValues[i + 1] = tmpQuat.y
        newValues[i + 2] = tmpQuat.z
        newValues[i + 3] = tmpQuat.w
      }
      const newTrack = new THREE.QuaternionKeyframeTrack(
        `${vrmBoneName}.quaternion`,
        track.times,
        newValues,
      )
      vrmAnimation.humanoidTracks.rotation.set(vrmBoneName, newTrack)
    } else if (property === 'position' && vrmBoneName === 'hips') {
      // hips 位移：从局部转世界空间（applyMatrix4(parentWorldMatrix)）
      const srcValues = track.values
      const newValues = new Float32Array(srcValues.length)
      for (let i = 0; i < srcValues.length; i += 3) {
        tmpVec.set(srcValues[i], srcValues[i + 1], srcValues[i + 2])
        tmpVec.applyMatrix4(tposeData.parentWorldMatrix)
        newValues[i] = tmpVec.x
        newValues[i + 1] = tmpVec.y
        newValues[i + 2] = tmpVec.z
      }
      const newTrack = new THREE.VectorKeyframeTrack(
        'hips.position',
        track.times,
        newValues,
      )
      vrmAnimation.humanoidTracks.translation.set('hips', newTrack)
    }
    // scale 和其他 property 跳过（VRM humanoid 不需要）
  }

  if (vrmAnimation.humanoidTracks.rotation.size === 0) return null
  return vrmAnimation
}

/**
 * 加载 Mixamo FBX 动画并 retarget 到 VRM。
 *
 * @param vrm 目标 VRM 模型
 * @param url FBX 文件 URL（用 convertFileSrc 转换后的 asset 协议 URL）
 * @param name 动画名（缓存 key，也是 clip 名）
 * @returns retarget 后的 AnimationClip
 */
export async function loadMixamoClip(
  vrm: VRM,
  url: string,
  name: string,
): Promise<THREE.AnimationClip> {
  const clipCache = getClipCache()
  const cached = clipCache.get(name)
  if (cached) return cached

  const loader = new FBXLoader()
  const fbx = await loader.loadAsync(url)

  const vrmAnimation = buildVrmAnimationFromMixamo(fbx)
  if (!vrmAnimation) {
    throw new Error(`FBX retarget 失败（无有效骨骼轨道）: ${name}`)
  }

  // 用官方 createVRMAnimationClip 生成 clip：
  // 内部处理 metaVersion 镜像 + normalized bone 节点名映射 + hips 位移缩放
  const clip = createVRMAnimationClip(vrmAnimation, vrm)
  clip.name = name

  // 释放 FBX 网格资源（只保留 clip 数据）
  fbx.traverse((o) => {
    const mesh = o as THREE.Mesh
    if (mesh.isMesh) {
      mesh.geometry?.dispose()
    }
  })

  clipCache.set(name, clip)
  console.log(`[VRM-FBX] retargeted ${name}: ${clip.tracks.length} tracks, ${clip.duration.toFixed(2)}s`)
  return clip
}
