/**
 * VRM 模型加载层（模型层）。
 *
 * 架构定位（动作 → 引擎 → 模型）：
 *  - 模型层（本文件）：负责 VRM 文件加载、版本适配、SpringBone 初始化
 *  - 引擎层（vrm-sdk.ts）：场景管理、渲染循环、AnimationMixer 统一驱动
 *  - 动作层（vrm-pose/vrm-fbx/vrm-vrma）：生成 VRMAnimation 对象
 *
 * VRM 版本差异处理：
 *  - VRM 0.x：默认朝 -Z（glTF 约定），需要 scene.rotation.y = Math.PI 让正面朝向 +Z 相机
 *    官方提供 VRMUtils.rotateVRM0(vrm) 完成此旋转
 *  - VRM 1.0：默认朝 +Z，不需要旋转
 *
 * SpringBone 初始化关键：
 *  pixiv three-vrm 的 SpringBone 在加载时基于 T-pose 调用 setInitState 记录
 *  _initialLocalRotation / _initialLocalChildPosition / _currentTail / _prevTail。
 *  后续若修改骨骼（如 applyBasePose 改 upperArm 让手臂下垂），
 *  必须重新调用 springBoneManager.reset() 让 SpringBone 基于新姿态重算。
 *
 *  但 scene.rotation.y = Math.PI 不会破坏 SpringBone 物理：
 *  SpringBone 的重力方向 gravityDir 是模型局部坐标系的 (0,-1,0)，
 *  scene 旋转只改世界矩阵，gravityDir 在 update 时通过 _getMatrixWorldToCenter
 *  变换到世界坐标系，所以重力始终是世界 Y 轴向下，头发自然下垂。
 *  （验证：VRMUtils.rotateVRM0 就是直接 set scene.rotation.y = Math.PI，
 *   官方设计就允许这样做）
 */

import * as THREE from 'three'
import { GLTFLoader } from 'three/examples/jsm/loaders/GLTFLoader.js'
import { VRMLoaderPlugin, VRMUtils, type VRM } from '@pixiv/three-vrm'

/**
 * 加载 VRM 模型（VRM 0.x / 1.0 自适应）。
 *
 * 流程：
 *  1. GLTFLoader + VRMLoaderPlugin 加载 .vrm 文件
 *  2. VRMUtils.rotateVRM0(vrm) 自动判断版本：
 *     - VRM 0.x：scene.rotation.y = Math.PI（让正面朝向 +Z 相机）
 *     - VRM 1.0：不旋转（已朝 +Z）
 *  3. 修复 VRM 0.x 纹理色彩空间（sRGB）
 *  4. vrm.update(0) 让 SpringBone / LookAt / Expression 进入稳定初始状态
 *  5. 缓存版本判断结果到 vrm.scene.userData.__vrmIsV0
 *     （isVRM0 后续读取缓存，避免用户旋转 scene.rotation.y 后回退检测误判）
 *
 * @param url .vrm 文件 URL（可用 convertFileSrc 转换）
 * @returns 加载的 VRM 实例（已应用版本适配，已初始化 SpringBone）
 */
export async function loadVrm(url: string): Promise<VRM> {
  const loader = new GLTFLoader()
  loader.register((parser) => new VRMLoaderPlugin(parser))

  const gltf = await loader.loadAsync(url)
  const vrm = gltf.userData.vrm as VRM
  if (!vrm) {
    throw new Error('GLTF 文件不包含 VRM 数据')
  }

  // 版本适配：VRM 0.x 自动旋转 scene.rotation.y = Math.PI，VRM 1.0 不旋转
  // 这是官方推荐做法，SpringBone 物理在 scene 旋转下仍正常（重力始终世界 Y 轴向下）
  VRMUtils.rotateVRM0(vrm)

  // 修复 VRM 0.x 纹理色彩空间：three.js r152+ 纹理默认按 Linear 处理，
  // VRM 0.x 的颜色纹理（diffuse map）实际是 sRGB，不修正会导致模型灰扑扑。
  // VRMUtils.traverseMaterials 可简化遍历，但为避免额外依赖直接用 traverse
  vrm.scene.traverse((obj) => {
    const mesh = obj as THREE.Mesh
    if (!mesh.isMesh || !mesh.material) return
    const mats = Array.isArray(mesh.material) ? mesh.material : [mesh.material]
    for (const mat of mats) {
      const m = mat as THREE.MeshStandardMaterial & {
        map: THREE.Texture | null
        emissiveMap: THREE.Texture | null
      }
      if (m.map) m.map.colorSpace = THREE.SRGBColorSpace
      if (m.emissiveMap) m.emissiveMap.colorSpace = THREE.SRGBColorSpace
    }
  })

  // 初始化 VRM：调用 update(0) 让 SpringBone / LookAt / Expression 进入稳定初始状态。
  // 此时模型处于 T-pose（未应用 BASE_POSE），SpringBone 基于 T-pose 初始化。
  // applyBasePose 在引擎层调用，调用后引擎层负责 reset SpringBone。
  vrm.update(0)

  // 缓存版本判断结果。isVRM0 后续读缓存，避免用户中键旋转 scene.rotation.y 后
  // 回退检测误判版本（applyBasePose 每帧调用，必须稳定返回相同结果）。
  vrm.scene.userData.__vrmIsV0 = detectVRM0(vrm)

  return vrm
}

/**
 * 重置 SpringBone 状态（基于当前骨骼世界矩阵重新记录初始态）。
 *
 * 调用时机：引擎层 applyBasePose 改完骨骼后调用，让 SpringBone 基于下垂态重算
 * _initialLocalRotation / _initialLocalChildPosition / _currentTail / _prevTail。
 *
 * @param vrm 目标 VRM 模型
 */
export function resetSpringBone(vrm: VRM): void {
  if (vrm.springBoneManager) {
    vrm.springBoneManager.reset()
  }
}

/**
 * 释放 VRM 模型资源（几何体/材质/纹理）。
 *
 * 使用官方 VRMUtils.deepDispose 递归释放所有资源，避免内存泄漏。
 * 切换模型时调用。
 *
 * @param vrm 要释放的 VRM 模型
 */
export function disposeVrm(vrm: VRM): void {
  VRMUtils.deepDispose(vrm.scene)
}

/**
 * 测量 VRM 模型的精确包围盒（顶点级，含骨骼皮肤变形，世界坐标）。
 *
 * 逐顶点应用 SkinnedMesh.applyBoneTransform，得到当前姿态的真实包围盒。
 * （旧的宽松版 measureVrmBounds 基于 geometry.boundingBox = T-pose，已删除：
 *   T-pose 双臂平伸比下垂姿态宽近一倍，用于穿透上报会让手臂两侧空白不穿透）
 *
 * 用途：
 *  1. 相机取景（loadVrmModel 时算一次，模型紧贴视野不浪费空间）
 *  2. 穿透上报（待机姿态的紧致矩形，手臂两侧空白处恢复穿透）
 *
 * 性能：逐顶点遍历全部网格（几万个顶点），加载时跑一次即可（几十 ms），
 *      不要在渲染循环中调用。待机时姿态不变，包围盒恒定，可缓存复用。
 *
 * 前置条件：骨骼已处于目标姿态（如 applyBasePose 后）且世界矩阵已刷新。
 *
 * @param vrm VRM 实例
 * @returns 包围盒 { min, max, size }
 */
export function measureVrmBoundsTight(vrm: VRM): {
  min: THREE.Vector3
  max: THREE.Vector3
  size: THREE.Vector3
} {
  // 骨骼变形依赖最新世界矩阵，先强制刷新全树
  vrm.scene.updateMatrixWorld(true)

  const box = new THREE.Box3()
  const vertex = new THREE.Vector3()

  vrm.scene.traverse((obj) => {
    const mesh = obj as THREE.Mesh
    if (!mesh.isMesh) return
    const skinned = mesh as THREE.SkinnedMesh
    if (skinned.isSkinnedMesh && skinned.skeleton) {
      // SkinnedMesh：逐顶点做骨骼皮肤变形，得到当前姿态的真实顶点位置
      // skeleton.update() 计算 boneMatrices（applyBoneTransform 依赖它），
      // 渲染时由 WebGLRenderer 自动调用，这里手动调用确保数据最新
      skinned.skeleton.update()
      const pos = mesh.geometry.attributes.position
      if (!pos) return
      for (let i = 0; i < pos.count; i++) {
        vertex.fromBufferAttribute(pos, i)
        skinned.applyBoneTransform(i, vertex)
        vertex.applyMatrix4(skinned.matrixWorld)
        box.expandByPoint(vertex)
      }
    } else {
      // 普通 Mesh：直接用世界矩阵变换的包围盒
      box.union(new THREE.Box3().setFromObject(mesh))
    }
  })

  if (box.isEmpty()) {
    box.set(new THREE.Vector3(-0.5, 0, -0.5), new THREE.Vector3(0.5, 1.5, 0.5))
  }
  const size = new THREE.Vector3()
  box.getSize(size)
  return { min: box.min, max: box.max, size }
}

/**
 * 检测 VRM 模型是否为 0.x 版本（仅在 loadVrm 时调用一次，结果缓存到 userData）。
 *
 * 检测策略（双保险）：
 *  1. 主：vrm.meta.metaVersion（'0' = VRM 0.x，'1' = VRM 1.0）—— 由 VRMLoaderPlugin 解析设置
 *  2. 回退：scene.rotation.y 是否为 Math.PI（rotateVRM0 对 0.x 设置此值）
 *     仅在 meta 缺失时使用；此函数在 loadVrm 末尾调用，scene.rotation.y 仍是
 *     rotateVRM0 设的初值，未被用户旋转污染
 *
 * @param vrm VRM 实例（已调用 rotateVRM0）
 * @returns true = VRM 0.x，false = VRM 1.0
 */
function detectVRM0(vrm: VRM): boolean {
  const metaVersion = vrm.meta?.metaVersion
  if (metaVersion === '0') return true
  if (metaVersion === '1') return false
  // 回退：meta 缺失时，靠 rotateVRM0 留下的 scene.rotation.y = Math.PI 判断
  return Math.abs(vrm.scene.rotation.y - Math.PI) < 0.01
}

/**
 * 判断 VRM 模型是否为 0.x 版本（读取 loadVrm 时缓存的检测结果）。
 *
 * 用于引擎层决定是否需要镜像 BASE_POSE（VRM 0.x 需要，1.0 不需要）。
 *
 * 关键：必须在 loadVrm 之后调用。loadVrm 时通过 detectVRM0 检测一次并缓存到
 * vrm.scene.userData.__vrmIsV0，后续 applyBasePose 每帧调用都读缓存，
 * 避免用户中键旋转 scene.rotation.y 后回退检测误判版本。
 *
 * @param vrm VRM 实例
 * @returns true = VRM 0.x，false = VRM 1.0
 */
export function isVRM0(vrm: VRM): boolean {
  const cached = vrm.scene.userData.__vrmIsV0
  if (typeof cached === 'boolean') return cached
  // 兜底：未经过 loadVrm 加载（理论上不会发生），实时检测
  return detectVRM0(vrm)
}
