/**
 * VRM Animation (.vrma) 动画加载器。
 *
 * .vrma 是 pixiv 官方 VRM 动画格式（glTF 容器 + VRMC_vrm_animation 扩展），
 * 通常从 Booth（https://booth.pm）等 VRM 资源站点下载。
 *
 * 与 Mixamo FBX 不同，.vrma 的骨骼命名已与 VRM humanoid 对齐，
 * 用 VRMAnimationLoaderPlugin + createVRMAnimationClip 自动生成 clip，无需手动 retarget。
 *
 * 流程：
 *  1. GLTFLoader 注册 VRMAnimationLoaderPlugin，加载 .vrma
 *  2. 从 gltf.userData.vrmAnimation 取出 VRMAnimation 实例
 *  3. createVRMAnimationClip(vrmAnimation, vrm) 生成 AnimationClip
 *
 * 与程序化动作系统（vrm-pose.ts）的关系：
 *  - 两者都输出 VRMAnimation，由 vrm-sdk.ts 的 createVRMAnimationClip 统一转换
 *  - 都通过 AnimationMixer 驱动，走相同的坐标系镜像管线
 *  - 同一时刻只有一个 clip action 活跃，新动作会 fade out 旧动作
 */

import * as THREE from 'three'
import { GLTFLoader } from 'three/examples/jsm/loaders/GLTFLoader.js'
import { VRMAnimationLoaderPlugin, createVRMAnimationClip, type VRMAnimation } from '@pixiv/three-vrm-animation'
import type { VRM } from '@pixiv/three-vrm'
import { getClipCache } from './vrm-sdk'

/**
 * 加载 VRM Animation (.vrma) 并生成 AnimationClip。
 *
 * 注意：VRMAnimationLoaderPlugin.afterRoot 把解析结果写入 gltf.userData.vrmAnimations
 * （复数数组，一个 .vrma 可含多个动画），不是 vrmAnimation（单数）。
 * 取数组第一个元素作为当前动作。
 *
 * @param vrm 目标 VRM 模型
 * @param url .vrma 文件 URL（用 convertFileSrc 转换后的 asset 协议 URL）
 * @param name 动画名（缓存 key，也是 clip 名）
 * @returns AnimationClip
 */
export async function loadVrmaClip(
  vrm: VRM,
  url: string,
  name: string,
): Promise<THREE.AnimationClip> {
  const clipCache = getClipCache()
  const cached = clipCache.get(name)
  if (cached) return cached

  const loader = new GLTFLoader()
  loader.register((parser) => new VRMAnimationLoaderPlugin(parser))

  const gltf = await loader.loadAsync(url)
  // 库 API：userData.vrmAnimations 是数组（复数），不是 vrmAnimation（单数）
  const vrmAnimations = gltf.userData.vrmAnimations as VRMAnimation[] | undefined
  const vrmAnimation = vrmAnimations?.[0]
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
  console.log(`[VRM-VRMA] loaded ${name}: ${clip.tracks.length} tracks, ${clip.duration.toFixed(2)}s`)
  return clip
}
