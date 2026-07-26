<script setup lang="ts">
/**
 * 桌面伴侣 VRM 3D 渲染窗口
 *
 * 基于 Three.js + @pixiv/three-vrm，替代 Live2D（PixiJS + pixi-live2d-display）。
 *
 * 职责：
 *  1. 用 Three.js 创建透明背景渲染场景（Scene/Camera/Renderer）
 *  2. 通过 get_pet_model_url 拿到 .vrm 文件路径，用 VRMLoaderPlugin 加载
 *  3. 应用 scale 渲染参数（来自 PetConfig），窗口大小跟随模型尺寸
 *  4. 节流上报伴侣矩形给 Rust（AABB 碰撞穿透）——上报左上角坐标 + 宽高
 *  5. 监听 pet-motion-request 事件播放表情/动作（阶段二实现完整动作，阶段一先用表情驱动）
 *  6. 监听 pet-model-changed / pet-config-changed 事件刷新模型与参数
 *  7. 鼠标按下调用原生 startDragging（穿透由 Rust 后台巡逻犬处理）
 *  8. 鼠标移动驱动 VRMLookAt 视线追踪
 *
 * VRM 相比 Live2D 的优势：
 *  - SpringBone 头发/裙摆物理自动生效（vrm.update 每帧调用即可）
 *  - LookAt 视线自动追踪鼠标位置
 *  - BlendShape 标准表情预设（happy/angry/sad/surprised/relaxed）
 *  - 模型来源丰富（VRoid Hub 海量免费模型）
 */

import { onBeforeUnmount, onMounted, ref } from 'vue'
import { getCurrentWindow, LogicalSize, PhysicalPosition, currentMonitor } from '@tauri-apps/api/window'
import { listen } from '@tauri-apps/api/event'
import { convertFileSrc } from '@tauri-apps/api/core'
import * as THREE from 'three'
import {
  createVrmScene,
  loadVrmModel,
  measureVrmBounds,
  setLookAt,
  setExpressionWithFade,
  playVrmMotion,
  playVrmClipMotion,
  stopVrmMotion,
  destroyVrmScene,
  type VrmSceneHandle,
} from '@/pet/vrm-sdk'
import { getPetConfig, getPetModelUrl, updatePetBounds, savePetPosition, type PetConfig, type PetMotionRequest } from '@/api'

const canvasRef = ref<HTMLCanvasElement | null>(null)
/** 错误信息，非空时显示在角落（仅错误情况显示，正常加载无文字） */
const errorText = ref('')

const petWindow = getCurrentWindow()

// ===== VRM 运行时状态（非响应式，避免 Vue 包装 Three.js 内部对象）=====
let vrmHandle: VrmSceneHandle | null = null

/** 当前已应用的配置（用于检测 config-changed 事件后是否需要重新应用）*/
let appliedConfig: PetConfig | null = null

/** 上次上报位置的时间戳（节流） */
let lastReportTime = 0
/** 节流间隔（ms），约 20fps 上报足够 */
const REPORT_INTERVAL_MS = 50

// ===== 事件取消监听器 =====
const unlistenCbs: Array<() => void> = []

// =====================================================================
//  模型加载与渲染
// =====================================================================

/**
 * 加载 VRM 模型。
 *
 * 后端 get_pet_model_url 返回 .vrm 文件绝对路径，
 * 用 convertFileSrc 转为 webview 可访问的 URL。
 */
async function loadModel(cfg: PetConfig): Promise<void> {
  if (!vrmHandle) return
  errorText.value = ''

  let vrmUrl: string
  try {
    const path = await getPetModelUrl()
    // 后端返回 .vrm 文件绝对路径，用 convertFileSrc 转为 URL
    vrmUrl = convertFileSrc(path)
  } catch (e) {
    errorText.value = `获取模型路径失败: ${e}`
    return
  }

  try {
    await loadVrmModel(vrmHandle, vrmUrl)
    await applyRenderParams(cfg)
  } catch (e) {
    const errStr = e instanceof Error ? `${e.name}: ${e.message}` : String(e)
    errorText.value = `模型加载失败: ${errStr}`
    console.error('[Pet] VRM load failed:', e)
  }
}

/**
 * 应用渲染参数（scale）并调整窗口大小。
 *
 * 方案：全屏透明窗口 + 模型在窗口内渲染。
 *
 * 窗口设为屏幕大小（全屏透明），模型按 scale 缩放后渲染在窗口内。
 * 这样动作再大也不会被窗口边界裁剪（跳舞/挥手手臂伸出也不受影响）。
 * 鼠标穿透由 Rust 后端根据 reportBounds 上报的模型 AABB 矩形决定：
 *   鼠标在模型矩形内 → 接收点击；在模型矩形外 → 穿透到桌面。
 *
 *  1. 把 cfg.scale 乘到 vrm.scene.scale（模型在世界坐标系中等比缩放）
 *  2. 测量缩放后的模型 AABB（世界坐标）
 *  3. 相机距离自适应：让模型占视野高度的 MODEL_FRAME_RATIO
 *  4. 窗口设为屏幕大小（全屏透明），模型在窗口底部居中
 *
 * scale 语义：1.0 = 默认大小，0.5 = 一半，2.0 = 两倍。
 */
const MODEL_FRAME_RATIO = 0.85 // 模型在视野中占的高度比例（留 15% 上下边距）

async function applyRenderParams(cfg: PetConfig): Promise<void> {
  if (!vrmHandle || !vrmHandle.vrm) return

  const vrm = vrmHandle.vrm
  // 1. 应用 scale（直接乘到 scene.scale，等比缩放整个模型）
  vrm.scene.scale.setScalar(cfg.scale)

  // 2. 测量缩放后的模型 AABB（世界坐标）
  const bounds = measureVrmBounds(vrm)
  const modelH = bounds.size.y
  const modelW = bounds.size.x
  if (modelH <= 0 || modelW <= 0) return

  // 3. 相机距离自适应：让模型占视野高度的 MODEL_FRAME_RATIO
  //    visibleWorldH = 2 * distance * tan(fov/2) = modelH / MODEL_FRAME_RATIO
  const fovRad = (vrmHandle.camera.fov * Math.PI) / 180
  const distance = modelH / MODEL_FRAME_RATIO / (2 * Math.tan(fovRad / 2))

  // 4. 窗口设为屏幕大小（全屏透明窗口，取消模型 AABB 裁剪限制）
  //    模型在窗口内渲染，动作超出原模型范围也不被裁剪
  let screenW = window.innerWidth
  let screenH = window.innerHeight
  try {
    const monitor = await currentMonitor()
    if (monitor) {
      const sf = monitor.scaleFactor
      screenW = Math.round(monitor.size.width / sf)
      screenH = Math.round(monitor.size.height / sf)
    }
  } catch {
    // 非 Tauri 环境用 window 尺寸
  }
  const targetW = Math.max(100, screenW)
  const targetH = Math.max(100, screenH)

  // 5. 相机看向模型中心，模型水平居中、垂直贴近窗口底部
  //    用窗口宽高比更新相机 aspect，避免拉伸变形
  vrmHandle.camera.aspect = targetW / targetH
  vrmHandle.camera.updateProjectionMatrix()
  const modelCenterY = bounds.min.y + modelH / 2
  // 相机 Y 定位：让模型底部贴近窗口底部（留少量边距）
  // 模型中心在视野中偏下：camera.y = modelCenterY，lookAt modelCenterY
  // 但窗口底部对应世界坐标 modelBottom，需要调整相机 Y 让模型底部可见
  // 简化：相机看向模型中心，模型自然居中显示
  vrmHandle.camera.position.set(0, modelCenterY, distance)
  vrmHandle.camera.lookAt(0, modelCenterY, 0)

  // 6. 调整 Tauri 窗口大小为全屏（逻辑像素）
  if (window.innerWidth !== targetW || window.innerHeight !== targetH) {
    try {
      petWindow.setSize(new LogicalSize(targetW, targetH))
    } catch {
      // 非 Tauri 环境忽略
    }
  }

  appliedConfig = cfg
  // 尺寸变化后立即上报新位置
  reportBounds(true)

  // 全屏窗口固定在屏幕原点，不再需要按模型位置定位
  // 但保留 position_x/y 用于首次启动时定位（全屏窗口 position 固定为 0,0）
  if (cfg.position_x !== 0 || cfg.position_y !== 0) {
    // 已有保存位置：全屏窗口固定原点，清除保存的位置偏移
  }
  try {
    await petWindow.setPosition(new PhysicalPosition(0, 0))
  } catch {
    // 非 Tauri 环境忽略
  }
}

// =====================================================================
//  鼠标穿透：上报伴侣矩形给 Rust 后台巡逻犬
// =====================================================================

/**
 * 上报伴侣矩形给 Rust 后台巡逻犬。
 *
 * 关键：上报的是**模型矩形左上角**坐标 + 宽高，不是中心点。
 * Rust patrol 用 (x, y, w, h) 做 AABB 碰撞需要左上角。
 *
 * VRM 模型在 Three.js 世界坐标中，需要投影到屏幕像素坐标。
 * 用相机投影模型 AABB 的 8 个角点，取 min/max 得到屏幕 AABB。
 */
function reportBounds(force = false): void {
  const now = performance.now()
  if (!force && now - lastReportTime < REPORT_INTERVAL_MS) return
  lastReportTime = now
  if (!vrmHandle || !vrmHandle.vrm) return

  const vrm = vrmHandle.vrm
  const bounds = measureVrmBounds(vrm)

  // 投影 8 个角点到屏幕坐标
  const corners = [
    new THREE.Vector3(bounds.min.x, bounds.min.y, bounds.min.z),
    new THREE.Vector3(bounds.max.x, bounds.min.y, bounds.min.z),
    new THREE.Vector3(bounds.min.x, bounds.max.y, bounds.min.z),
    new THREE.Vector3(bounds.max.x, bounds.max.y, bounds.min.z),
    new THREE.Vector3(bounds.min.x, bounds.min.y, bounds.max.z),
    new THREE.Vector3(bounds.max.x, bounds.min.y, bounds.max.z),
    new THREE.Vector3(bounds.min.x, bounds.max.y, bounds.max.z),
    new THREE.Vector3(bounds.max.x, bounds.max.y, bounds.max.z),
  ]

  let minX = Infinity, minY = Infinity, maxX = -Infinity, maxY = -Infinity
  for (const c of corners) {
    c.project(vrmHandle.camera)
    // NDC [-1,1] → 屏幕像素 [0, width/height]
    const sx = (c.x + 1) / 2 * window.innerWidth
    const sy = (1 - (c.y + 1) / 2) * window.innerHeight
    if (sx < minX) minX = sx
    if (sy < minY) minY = sy
    if (sx > maxX) maxX = sx
    if (sy > maxY) maxY = sy
  }

  const w = maxX - minX
  const h = maxY - minY
  if (w <= 0 || h <= 0) return

  updatePetBounds(minX, minY, w, h, isDragging).catch(() => {
    // 非 Tauri 环境忽略
  })
}

/** 是否正在拖拽（用于上报 bounds 与 Rust 穿透协作）*/
let isDragging = false

// =====================================================================
//  动作播放：emotion 别名 → VRM 骨骼动作 + 表情（vrm-pose.ts 驱动）
// =====================================================================

/**
 * 播放动作。
 *
 * motion_name 映射到 vrm-pose.ts 的预定义动作：
 *   - 情绪别名（happy/surprised/shy/thinking/shakehead/nod/wave/bow/dance/sit）
 *     → 骨骼动作 + 表情联动
 *   - neutral 停止当前动作，fade out 回基础姿态
 *
 * 动作系统自动处理 fade in/out、骨骼插值、表情权重。
 * 循环动作（dance/sit）持续到下次切换；一次性动作（wave/nod）自动结束。
 */
/** emotion 别名 → pose 动作名映射 */
const EMOTION_TO_MOTION: Record<string, string> = {
  happy: 'happy',
  wink: 'wave',      // wink 映射为挥手
  nod: 'nod',
  thinking: 'thinking',
  surprised: 'surprised',
  shy: 'shy',
  shakehead: 'shakehead',
  wave: 'wave',
  bow: 'bow',
  dance: 'dance',
  sit: 'sit',
  neutral: '',       // 特殊：停止动作
}

/** 可用的 Mixamo clip 动画名（从后端加载，有 .fbx 文件的动作优先用 clip） */
const availableClipMotions = new Set<string>()

/** 加载可用的 clip 动画清单（启动时调用一次） */
async function loadAvailableClips(): Promise<void> {
  try {
    const { invoke } = await import('@tauri-apps/api/core')
    const clips: string[] = await invoke('list_available_animations')
    availableClipMotions.clear()
    for (const name of clips) {
      availableClipMotions.add(name)
    }
    console.log('[Pet] 可用 clip 动画:', clips)
  } catch (e) {
    console.warn('[Pet] 加载 clip 动画清单失败，将回退程序化动作:', e)
  }
}

/** 循环动作集合（dance/sit 循环播放，其他一次性） */
const LOOP_MOTIONS = new Set(['dance', 'sit'])

function playMotion(motionName: string, _duration: number, _restorePolicy: number): void {
  if (!vrmHandle || !vrmHandle.vrm) return
  try {
    // neutral 特殊：停止当前动作
    if (motionName === 'neutral') {
      stopVrmMotion(vrmHandle)
      clearAllExpressions()
      return
    }
    // motionName 可能是：情绪别名（happy/surprised）、motion_id（wave/angry/excited）、小写文件名
    // 优先查 EMOTION_TO_MOTION 映射，映射不到则直接用 motionName 作为动作名
    const motion = EMOTION_TO_MOTION[motionName] ?? motionName
    if (!motion) {
      console.warn('[Pet] 未知动作名，跳过:', motionName)
      return
    }
    // 优先用 Mixamo clip 动画（若存在 .fbx 文件），否则回退程序化 pose 动作
    const handle = vrmHandle
    if (availableClipMotions.has(motion)) {
      const loop = LOOP_MOTIONS.has(motion)
      playVrmClipMotion(handle, motion, loop).catch((e) => {
        console.warn(`[Pet] clip 动画 ${motion} 播放失败，回退程序化动作:`, e)
        playVrmMotion(handle, motion)
      })
    } else {
      playVrmMotion(handle, motion)
    }
  } catch (e) {
    console.warn('[Pet] motion exception:', e)
  }
}

/** 清空所有正在渐变的表情（淡出回零） */
function clearAllExpressions(): void {
  if (!vrmHandle) return
  for (const name of vrmHandle.expressionTransitions.keys()) {
    setExpressionWithFade(vrmHandle, name, 0, 6)
  }
}

// =====================================================================
//  生命周期
// =====================================================================

onMounted(async () => {
  const canvas = canvasRef.value
  if (!canvas) {
    errorText.value = 'Canvas 元素未找到'
    return
  }

  // 加载可用 clip 动画清单（不阻塞渲染，失败则回退程序化动作）
  loadAvailableClips()

  // 1. 创建 Three.js VRM 渲染场景（透明背景）
  try {
    vrmHandle = createVrmScene(canvas, window.innerWidth, window.innerHeight)
  } catch (e) {
    errorText.value = `渲染器创建失败: ${e}`
    return
  }

  // 2. 先注册窗口尺寸变化回调：applyRenderParams 中的 setSize 会触发 resize，
  //    必须在 loadModel 之前注册，否则 resize 事件丢失导致 canvas/renderer 尺寸不同步
  const onResize = () => {
    if (!canvas || !vrmHandle) return
    const w = window.innerWidth
    const h = window.innerHeight
    if (w > 0 && h > 0) {
      canvas.width = w
      canvas.height = h
      vrmHandle.camera.aspect = w / h
      vrmHandle.camera.updateProjectionMatrix()
      vrmHandle.renderer.setSize(w, h, false)
    }
  }
  window.addEventListener('resize', onResize)
  unlistenCbs.push(() => window.removeEventListener('resize', onResize))

  // 3. 加载初始配置 + 模型
  try {
    const cfg = await getPetConfig()
    await loadModel(cfg)
  } catch (e) {
    errorText.value = `配置/模型加载失败: ${e}`
  }

  // 4. 启动每帧上报（通过 onTick 回调）
  if (vrmHandle) {
    vrmHandle.onTick = () => reportBounds(false)
  }

  // 5. 监听事件
  setupEventListeners()

  // 6. 鼠标事件（拖拽 + 视线追踪）
  setupMouseEvents()

  // 屏蔽右键菜单
  const onContextMenu = (e: MouseEvent) => e.preventDefault()
  window.addEventListener('contextmenu', onContextMenu)
  unlistenCbs.push(() => window.removeEventListener('contextmenu', onContextMenu))
})

onBeforeUnmount(() => {
  unlistenCbs.splice(0).forEach((cb) => cb())
  try {
    if (vrmHandle) {
      destroyVrmScene(vrmHandle)
      vrmHandle = null
    }
  } catch {
    // 忽略销毁错误
  }
})

// =====================================================================
//  事件监听
// =====================================================================

function setupEventListeners(): void {
  listen<PetMotionRequest>('pet-motion-request', (event) => {
    const p = event.payload
    if (p) {
      playMotion(p.motion_name, p.duration, p.restore_policy)
    }
  }).then((un) => unlistenCbs.push(un))

  listen<string>('pet-model-changed', () => {
    if (appliedConfig) {
      loadModel(appliedConfig).catch((e) => console.error('[Pet] model reload failed:', e))
    }
  }).then((un) => unlistenCbs.push(un))

  listen<PetConfig>('pet-config-changed', (event) => {
    const cfg = event.payload
    if (cfg) {
      applyRenderParams(cfg).catch(() => {})
    }
  }).then((un) => unlistenCbs.push(un))

  // 动作列表变化：VRM 不需要重载模型（表情是运行时设置的，非模型内嵌）
  // 但模型切换时仍需重载，此处保留监听用于未来扩展
  listen('pet-motion-list-changed', () => {
    // VRM 表情是运行时驱动，无需重载模型
  }).then((un) => unlistenCbs.push(un))

  listen('pet-drag-released', async () => {
    isDragging = false
    reportBounds(true)
    // 拖拽结束：保存窗口位置（物理像素）
    try {
      const pos = await petWindow.outerPosition()
      savePetPosition(pos.x, pos.y).catch(() => {})
    } catch {
      // 非 Tauri 环境忽略
    }
  }).then((un) => unlistenCbs.push(un))
}

/**
 * 鼠标事件：拖拽 + 视线追踪 + 中键旋转。
 *
 * 左键：启动原生窗口拖拽（穿透由 Rust 处理）
 * 中键：拖拽旋转模型（俯仰 + 偏航），松开恢复
 * 移动：驱动 VRMLookAt 视线追踪
 */
/** 中键旋转状态 */
let isRotating = false
let rotateStartX = 0
let rotateStartY = 0
let rotateStartUserX = 0
let rotateStartUserY = 0
/** 用户旋转灵敏度（弧度/像素） */
const ROTATE_SENSITIVITY = 0.01
/** 俯仰角限制（弧度），避免翻转到头顶下方 */
const PITCH_LIMIT = Math.PI / 3

function setupMouseEvents(): void {
  const onMouseDown = async (e: MouseEvent) => {
    if (!vrmHandle || !vrmHandle.vrm) return

    if (e.button === 1) {
      // 中键：启动模型旋转
      e.preventDefault()
      isRotating = true
      // 旋转期间临时禁用穿透（复用 dragging 标志：巡逻犬看到 dragging=true 时不切穿透）
      isDragging = true
      reportBounds(true)
      rotateStartX = e.clientX
      rotateStartY = e.clientY
      rotateStartUserX = vrmHandle.userRotation.x
      rotateStartUserY = vrmHandle.userRotation.y
      return
    }

    if (e.button === 0) {
      // 左键：启动窗口拖拽
      isDragging = true
      reportBounds(true)
      try {
        await petWindow.startDragging()
      } catch {
        // 非 Tauri 环境忽略
      }
    }
  }

  const onMouseMove = (e: MouseEvent) => {
    if (!vrmHandle || !vrmHandle.vrm) return

    // 中键拖拽旋转：水平移动 → 偏航（Y），垂直移动 → 俯仰（X）
    if (isRotating) {
      const dx = e.clientX - rotateStartX
      const dy = e.clientY - rotateStartY
      vrmHandle.userRotation.y = rotateStartUserY + dx * ROTATE_SENSITIVITY
      vrmHandle.userRotation.x = Math.max(
        -PITCH_LIMIT,
        Math.min(PITCH_LIMIT, rotateStartUserX + dy * ROTATE_SENSITIVITY),
      )
      return
    }

    // 视线追踪：屏幕坐标 → NDC → 世界坐标（z=0 平面）
    const ndcX = (e.clientX / window.innerWidth) * 2 - 1
    const ndcY = -(e.clientY / window.innerHeight) * 2 + 1
    const raycaster = new THREE.Raycaster()
    raycaster.setFromCamera(new THREE.Vector2(ndcX, ndcY), vrmHandle.camera)
    const plane = new THREE.Plane(new THREE.Vector3(0, 0, 1), 0)
    const target = new THREE.Vector3()
    raycaster.ray.intersectPlane(plane, target)
    if (target) {
      setLookAt(vrmHandle.vrm, target.x, target.y, target.z)
    }
  }

  const onMouseUp = (e: MouseEvent) => {
    if (e.button === 1) {
      isRotating = false
      isDragging = false
      reportBounds(true)
    } else if (e.button === 0) {
      isDragging = false
    }
  }

  // 阻止中键默认行为（浏览器自动滚动）
  const onAuxclick = (e: MouseEvent) => e.preventDefault()
  const onWheel = (e: WheelEvent) => {
    // 中键按下时滚动会触发，阻止默认
    if (isRotating) e.preventDefault()
  }

  window.addEventListener('mousedown', onMouseDown)
  window.addEventListener('mousemove', onMouseMove)
  window.addEventListener('mouseup', onMouseUp)
  window.addEventListener('auxclick', onAuxclick)
  window.addEventListener('wheel', onWheel, { passive: false })
  unlistenCbs.push(() => {
    window.removeEventListener('mousedown', onMouseDown)
    window.removeEventListener('mousemove', onMouseMove)
    window.removeEventListener('mouseup', onMouseUp)
    window.removeEventListener('auxclick', onAuxclick)
    window.removeEventListener('wheel', onWheel)
  })
}
</script>

<template>
  <!-- 错误信息（仅错误时显示，正常加载无任何文字） -->
  <div v-if="errorText" class="pet-error-overlay">
    <div class="pet-error-text">{{ errorText }}</div>
  </div>
  <canvas ref="canvasRef" class="pet-canvas" />
</template>

<style scoped>
.pet-canvas {
  display: block;
  width: 100vw;
  height: 100vh;
}

.pet-error-overlay {
  position: fixed;
  top: 8px;
  left: 8px;
  right: 8px;
  z-index: 9999;
  pointer-events: none;
  font-family: 'Consolas', 'Segoe UI', sans-serif;
  font-size: 12px;
  line-height: 1.5;
}

.pet-error-text {
  padding: 6px 10px;
  background: rgba(180, 30, 30, 0.85);
  color: #fff;
  border-radius: 4px;
  display: inline-block;
  word-break: break-word;
  max-width: 100%;
}
</style>

<style>
/*
 * 桌面伴侣窗口全局：强制透明背景，无溢出。
 * 用 !important 覆盖 App.vue 中 body { background-color: #fff / #101014 }，
 * 否则透明 Tauri 窗口会显示为白/黑色盒子。
 */
html,
body,
#app {
  margin: 0 !important;
  padding: 0 !important;
  overflow: hidden;
  background: transparent !important;
}
</style>
