/**
 * VRM 视图层（缩放独立模块）。
 *
 * 核心设计原则：vrm.scene 永不缩放、永不移动。
 *
 * 为什么把缩放从 three.js 场景中剥离：
 *  - 旧方案把 scale 乘到 vrm.scene.scale，会连带改变所有骨骼的世界矩阵，
 *    SpringBone 物理基于世界矩阵记录初始态 → scale 一变物理就失真（头发散开/位置错乱）
 *  - 旧方案窗口和相机固定，模型在固定窗口内放大 → 溢出部分被裁剪
 *  - 旧方案 scene.position.y 补偿中心漂移，与鼠标拖拽旋转、穿透上报相互牵扯，逻辑混乱
 *
 * 本模块的缩放方案：
 *  - 相机在模型加载时摆好一次（computeCameraFit），之后永不移动
 *  - 模型在世界坐标中保持原始尺寸（scale 恒 1，position 恒 0）
 *  - 缩放 = 纯窗口大小调整（windowSizeForScale）：
 *    窗口变大 → 同样的视野内容渲染到更多像素 → 模型视觉变大
 *    相机视野内容恒定 → 模型在窗口中占比恒定 → 任何 scale 下都不裁剪
 *  - SpringBone 世界矩阵完全不受缩放影响 → 头发物理永远稳定
 */

import * as THREE from 'three'

/** 模型包围盒（世界坐标）的最小信息集 */
export interface ModelBounds {
  min: THREE.Vector3
  max: THREE.Vector3
  size: THREE.Vector3
}

/**
 * 相机取景参数（恒定，模型加载时计算一次）。
 *
 * 相机摆好后永不移动，缩放通过窗口大小实现，因此这些参数与 scale 无关。
 */
export interface CameraFit {
  /** 相机注视点（模型包围盒中心，世界坐标） */
  lookAt: THREE.Vector3
  /** 相机到注视点的距离（沿 +Z 轴） */
  distance: number
  /** 建议窗口宽高比（W/H），宽度方向留足动作边距 */
  aspect: number
}

/** 模型在视野中占的高度比例（留 30% 边距给动作挥展，不裁剪） */
const MODEL_FRAME_RATIO = 0.70
/** 窗口宽度方向边距系数（基于模型宽高比，手臂动作不溢出） */
const WIDTH_MARGIN = 1.15
/** 窗口最小宽高比（防止极端细长模型时窗口过窄） */
const MIN_ASPECT = 0.45
/** scale=1.0 时窗口高度占屏幕高度的比例 */
const WINDOW_SCREEN_RATIO = 0.70
/** 窗口最大高度占屏幕高度的比例（防止大 scale 时窗口超出屏幕） */
const MAX_WINDOW_SCREEN_RATIO = 0.95
/** 窗口最小高度（像素），防止过小看不到模型 */
const MIN_WINDOW_HEIGHT = 200

/**
 * 计算相机取景参数（模型加载时调用一次）。
 *
 * 距离由高度决定：让模型包围盒高度占视野 MODEL_FRAME_RATIO。
 * 宽高比由模型宽度决定：保证宽度方向同样装得下（留 WIDTH_MARGIN 边距）。
 *
 * @param bounds 模型待机姿态的精确包围盒（measureVrmBoundsTight）
 * @param fovDeg 相机垂直视场角（度）
 * @returns 取景参数（恒定，与 scale 无关）
 */
export function computeCameraFit(bounds: ModelBounds, fovDeg: number): CameraFit {
  const lookAt = new THREE.Vector3().addVectors(bounds.min, bounds.max).multiplyScalar(0.5)

  const fovVRad = (fovDeg * Math.PI) / 180
  // 可见高度 = size.y / MODEL_FRAME_RATIO = 2 · distance · tan(fovV/2)
  const distance = (bounds.size.y / MODEL_FRAME_RATIO) / (2 * Math.tan(fovVRad / 2))

  // 宽度方向：可见宽度 = 可见高度 × aspect ≥ size.x × WIDTH_MARGIN
  // → aspect ≥ (size.x / size.y) × WIDTH_MARGIN（MODEL_FRAME_RATIO 在高度侧已留边距）
  const aspect = Math.max((bounds.size.x / bounds.size.y) * WIDTH_MARGIN, MIN_ASPECT)

  return { lookAt, distance, aspect }
}

/**
 * 按 scale 计算窗口像素尺寸（缩放的唯一作用点）。
 *
 * 窗口高度 = 屏幕高 × WINDOW_SCREEN_RATIO × scale，宽高比按 cameraFit.aspect。
 * 窗口同比缩放时模型占比恒定（视野内容等比渲染到窗口），任何 scale 都不裁剪。
 *
 * 上限 clamp 到屏幕 95%：宽高同比缩小，模型占比仍恒定，不会裁剪。
 *
 * @param fit 相机取景参数（computeCameraFit 的结果）
 * @param screenH 屏幕逻辑高度（像素）
 * @param scale 用户缩放（PetConfig.scale，1.0 = 基准尺寸）
 * @returns 窗口尺寸（逻辑像素）
 */
export function windowSizeForScale(
  fit: CameraFit,
  screenH: number,
  scale: number,
): { width: number; height: number } {
  const baseHeight = screenH * WINDOW_SCREEN_RATIO
  let height = Math.round(baseHeight * scale)
  // 上下限 clamp（宽高同比，模型占比恒定）
  height = Math.max(MIN_WINDOW_HEIGHT, Math.min(height, Math.round(screenH * MAX_WINDOW_SCREEN_RATIO)))
  const width = Math.round(height * fit.aspect)
  return { width, height }
}
