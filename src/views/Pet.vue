<script setup lang="ts">
/**
 * 桌面伴侣 VRM 3D 渲染窗口
 *
 * 基于 Three.js + @pixiv/three-vrm，替代 Live2D（PixiJS + pixi-live2d-display）。
 *
 * 职责：
 *  1. 用 Three.js 创建透明背景渲染场景（Scene/Camera/Renderer）
 *  2. 通过 get_pet_model_url 拿到 .vrm 文件路径，用 VRMLoaderPlugin 加载
 *  3. 应用 scale 渲染参数：纯窗口大小调整（vrm-view.ts），模型/相机永不缩放移动
 *  4. 监听 pet-motion-request 事件播放表情/动作
 *  5. 监听 pet-model-changed / pet-config-changed 事件刷新模型与参数
 *  6. 装配交互引擎 drag-engine.ts（鼠标穿透/拖拽/旋转/视线追踪全部委托）
 *
 * 三层分离架构：
 *  - 模型层（vrm-loader.ts）：VRM 加载、版本适配（0.x/1.0）、SpringBone 初始化
 *  - 引擎层（vrm-sdk.ts）：场景管理、渲染循环、AnimationMixer 统一驱动
 *  - 动作层（vrm-pose/vrm-fbx/vrm-vrma）：JSON/FBX/VRMA 三种动作源
 *  - 视图层（vrm-view.ts）：相机取景 + 缩放窗口尺寸计算（本文件只做装配）
 *  - 交互层（drag-engine.ts）：鼠标穿透/拖拽/旋转/视线追踪独立引擎，便于调试
 */

import { onBeforeUnmount, onMounted, ref } from 'vue'
import { getCurrentWindow, LogicalSize, PhysicalPosition, currentMonitor } from '@tauri-apps/api/window'
import { listen } from '@tauri-apps/api/event'
import { convertFileSrc } from '@tauri-apps/api/core'
import {
  createVrmScene,
  loadVrmModel,
  setExpressionWithFade,
  playVrmMotion,
  playVrmClipMotion,
  stopVrmMotion,
  destroyVrmScene,
  type VrmSceneHandle,
} from '@/pet/vrm-sdk'
import { createDragEngine } from '@/pet/drag-engine'
import { windowSizeForScale } from '@/pet/vrm-view'
import { getPetConfig, getPetModelUrl, type PetConfig, type PetMotionRequest } from '@/api'

const canvasRef = ref<HTMLCanvasElement | null>(null)
/** 错误信息，非空时显示在角落（仅错误情况显示，正常加载无文字） */
const errorText = ref('')

const petWindow = getCurrentWindow()

// ===== VRM 运行时状态（非响应式，避免 Vue 包装 Three.js 内部对象）=====
let vrmHandle: VrmSceneHandle | null = null

/** 交互引擎（鼠标穿透/拖拽/旋转/视线追踪，独立模块便于调试） */
let dragEngine: ReturnType<typeof createDragEngine> | null = null

/** 当前已应用的配置（用于检测 config-changed 事件后是否需要重新应用）*/
let appliedConfig: PetConfig | null = null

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
 * 应用渲染参数（scale）——纯窗口大小调整。
 *
 * 缩放方案（vrm-view.ts，与 three.js 场景完全解耦）：
 *  - 相机在 loadVrmModel 时已摆好（cameraFit），永不移动
 *  - 模型 scale 恒 1、position 恒 0，SpringBone 世界矩阵不受缩放影响
 *    （旧方案把 scale 乘到 vrm.scene.scale → SpringBone 初始态失真 → 头发散开）
 *  - scale 只调窗口像素尺寸：窗口变大 → 同样的视野内容渲染到更多像素 →
 *    模型视觉变大；视野内容恒定 → 模型占比恒定 → 任何 scale 都不裁剪
 *  - 视觉大小与 scale 严格成正比（百分比真正生效）
 */
async function applyRenderParams(cfg: PetConfig): Promise<void> {
  if (!vrmHandle || !vrmHandle.vrm || !vrmHandle.cameraFit) return

  // 1. 屏幕尺寸（窗口基准）
  let screenH = 1080
  let screenW = 1920
  try {
    const monitor = await currentMonitor()
    if (monitor) {
      const sf = monitor.scaleFactor
      screenH = monitor.size.height / sf
      screenW = monitor.size.width / sf
    }
  } catch {
    // 非 Tauri 环境用默认值
  }

  // 2. 按 scale 计算窗口尺寸（缩放的唯一作用点）
  const { width: targetW, height: targetH } = windowSizeForScale(
    vrmHandle.cameraFit,
    screenH,
    cfg.scale,
  )

  // 3. 调整 Tauri 窗口大小（resize 事件会同步 canvas/renderer/相机 aspect）
  if (window.innerWidth !== targetW || window.innerHeight !== targetH) {
    try {
      await petWindow.setSize(new LogicalSize(targetW, targetH))
    } catch {
      // 非 Tauri 环境忽略
    }
  }

  appliedConfig = cfg
  // 尺寸变化后重新上报模型矩形（Rust 巡逻线程粗判用，由交互引擎处理）
  setTimeout(() => dragEngine?.reportModelRect(), 100)

  // 4. 窗口定位：优先用保存的 position，否则默认屏幕左下角
  if (cfg.position_x === 0 && cfg.position_y === 0) {
    try {
      const x = Math.round(screenW * 0.05)
      const y = Math.round(screenH - targetH - 60) // 60px 预留任务栏高度
      await petWindow.setPosition(new PhysicalPosition(x, y))
    } catch {
      // 非 Tauri 环境忽略
    }
  }
}

// =====================================================================
//  动作播放：emotion 别名 → VRM 骨骼动作 + 表情（vrm-pose.ts 驱动）
// =====================================================================

/**
 * 播放动作。
 *
 * motion_name 映射到 vrm-pose.ts 的预定义动作：
 *   - 情绪别名（happy/surprised/shy/thinking/shakehead/nod/wave/bow/dance/sit
 *     以及 wipe_sweat/yawn/run/shelter/idea/angry/sleepy/cheer/clap/shiver/stretch/peek/jump）
 *     → 骨骼动作 + 表情联动
 *   - neutral 停止当前动作，fade out 回基础姿态
 *
 * 动作系统自动处理 fade in/out、骨骼插值、表情权重。
 * 循环动作（dance/sit/run/shelter/shiver/sleepy）持续到下次切换；一次性动作（wave/nod）自动结束。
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
  wipe_sweat: 'wipe_sweat',
  yawn: 'yawn',
  run: 'run',
  shelter: 'shelter',
  idea: 'idea',
  angry: 'angry',
  sleepy: 'sleepy',
  cheer: 'cheer',
  clap: 'clap',
  shiver: 'shiver',
  stretch: 'stretch',
  peek: 'peek',
  jump: 'jump',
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

/** 循环动作集合（dance/sit/run/shelter/shiver/sleepy 循环播放，其他一次性） */
const LOOP_MOTIONS = new Set(['dance', 'sit', 'run', 'shelter', 'shiver', 'sleepy'])
/** 循环动作默认限时（秒），超过后自动回待机 */
const LOOP_MOTION_MAX_DURATION = 10
/** 一次性动作默认限时（秒），0 = 用动作自身 duration */
const ONE_SHOT_DEFAULT_DURATION = 0

function playMotion(motionName: string, duration: number, restorePolicy: number): void {
  if (!vrmHandle || !vrmHandle.vrm) return
  try {
    // neutral 特殊：停止当前动作，清栈回待机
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

    const handle = vrmHandle
    const loop = LOOP_MOTIONS.has(motion)
    // duration 语义：0 = 用默认值；>0 = 调用方指定时长
    const effectiveDuration = duration > 0
      ? duration
      : (loop ? LOOP_MOTION_MAX_DURATION : ONE_SHOT_DEFAULT_DURATION)

    // 优先用 Mixamo clip 动画（若存在 .fbx/.vrma 文件），否则回退程序化 pose 动作
    if (availableClipMotions.has(motion)) {
      playVrmClipMotion(handle, motion, loop, effectiveDuration, restorePolicy).then((ok) => {
        // clip 加载失败时回退程序化动作（restorePolicy=1 避免重复压栈）
        if (!ok) {
          playVrmMotion(handle, motion, effectiveDuration, 1)
        }
      }).catch((e) => {
        console.warn(`[Pet] clip 动画 ${motion} 播放失败，回退程序化动作:`, e)
        playVrmMotion(handle, motion, effectiveDuration, 1)
      })
    } else {
      playVrmMotion(handle, motion, effectiveDuration, restorePolicy)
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

  // 2. 创建交互引擎（鼠标穿透/拖拽/旋转/视线追踪，独立模块）
  //    用 getter 传 vrmHandle：模型切换时 handle 引用会变，getter 始终取最新值
  dragEngine = createDragEngine(() => vrmHandle, petWindow)

  // 3. 先注册窗口尺寸变化回调：applyRenderParams 中的 setSize 会触发 resize，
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

  // 4. 加载初始配置 + 模型
  try {
    const cfg = await getPetConfig()
    await loadModel(cfg)
    // 模型加载后上报 AABB 矩形（Rust 巡逻线程粗判用，由交互引擎处理）
    dragEngine?.reportModelRect()
  } catch (e) {
    errorText.value = `配置/模型加载失败: ${e}`
  }

  // 5. 监听事件（动作/模型/配置切换，Rust 穿透事件由 drag-engine 自行监听）
  setupEventListeners()

  // 6. 启动交互引擎（注册 Rust 事件 + 鼠标事件监听）
  dragEngine?.setup()

  // 屏蔽右键菜单
  const onContextMenu = (e: MouseEvent) => e.preventDefault()
  window.addEventListener('contextmenu', onContextMenu)
  unlistenCbs.push(() => window.removeEventListener('contextmenu', onContextMenu))
})

onBeforeUnmount(() => {
  unlistenCbs.splice(0).forEach((cb) => cb())
  // 先销毁交互引擎（移除鼠标/Rust 事件监听），再销毁渲染场景
  dragEngine?.destroy()
  dragEngine = null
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
      loadModel(appliedConfig).then(() => {
        dragEngine?.reportModelRect()
      }).catch((e) => console.error('[Pet] model reload failed:', e))
    }
  }).then((un) => unlistenCbs.push(un))

  listen<PetConfig>('pet-config-changed', (event) => {
    const cfg = event.payload
    if (cfg) {
      applyRenderParams(cfg).catch(() => {})
      // 窗口尺寸变化后重新上报模型矩形（由交互引擎处理）
      setTimeout(() => dragEngine?.reportModelRect(), 100)
    }
  }).then((un) => unlistenCbs.push(un))

  // 注：pet-cursor-enter / pet-cursor-leave / pet-drag-released 事件
  //     已由 drag-engine.ts 内部监听处理，这里不再重复注册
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
