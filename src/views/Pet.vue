<script setup lang="ts">
/**
 * 桌宠窗口组件
 *
 * 职责：
 *  1. 创建 Canvas 并实例化 PetEngine
 *  2. 主循环中节流上报桌宠矩形给 Rust（用于 AABB 碰撞穿透）
 *  3. 鼠标按下调用原生 startDragging（穿透由 Rust 处理，能触发 mousedown 即在桌宠上）
 *
 * 穿透原理（Rust 后台巡逻犬）：
 *  前端 setIgnoreCursorEvents(true) 后会收不到事件，无法检测鼠标移回。
 *  改为 Rust 后端每 30ms 主动获取全局鼠标坐标（Win32 GetCursorPos + ScreenToClient），
 *  与前端上报的桌宠矩形做 AABB 碰撞：
 *    鼠标在桌宠矩形内 → setIgnoreCursorEvents(false) 接收点击
 *    鼠标在桌宠矩形外 → setIgnoreCursorEvents(true) 穿透到桌面
 *  前端只管每帧把桌宠位置报给 Rust，其余交给后端。
 */

import { onBeforeUnmount, onMounted, ref } from 'vue'
import { getCurrentWindow } from '@tauri-apps/api/window'
import { listen } from '@tauri-apps/api/event'
import { PetEngine } from '@/pet/PetEngine'
import { PET_ASSET_DEF, resolvePetAssetUrl } from '@/pet/petConfig'
import { updatePetBounds } from '@/api'

const canvasRef = ref<HTMLCanvasElement | null>(null)
let engine: PetEngine | null = null

const petWindow = getCurrentWindow()

/** 上次上报位置的时间戳（节流） */
let lastReportTime = 0
/** 节流间隔（ms），约 20fps 上报足够 */
const REPORT_INTERVAL_MS = 50

/**
 * 节流上报桌宠矩形给 Rust。
 * @param force 强制上报（不受节流限制，用于初始化/拖拽开始）
 */
function reportBounds(force = false): void {
  const now = performance.now()
  if (!force && now - lastReportTime < REPORT_INTERVAL_MS) return
  lastReportTime = now
  if (!engine) return
  const t = engine.transform
  const w = engine.frameWidth * engine.scaleValue
  const h = engine.frameHeight * engine.scaleValue
  updatePetBounds(t.pos.x, t.pos.y, w, h, engine.isDragging()).catch(() => {
    // 非 Tauri 环境忽略
  })
}

onMounted(async () => {
  const canvas = canvasRef.value
  if (!canvas) return

  // Canvas 尺寸 = 窗口客户区（逻辑像素）
  canvas.width = window.innerWidth
  canvas.height = window.innerHeight

  engine = new PetEngine(canvas, PET_ASSET_DEF, resolvePetAssetUrl)
  await engine.init()

  // 注入上报钩子：每帧渲染后上报位置
  engine.onAfterFrame = () => reportBounds(false)
  // 初始强制上报一次
  reportBounds(true)

  engine.start()

  // 鼠标坐标转换：client → canvas 像素坐标
  const toCanvas = (clientX: number, clientY: number) => {
    const rect = canvas.getBoundingClientRect()
    return { x: clientX - rect.left, y: clientY - rect.top }
  }

  // 鼠标按下：用原生 startDragging（穿透由 Rust 控制，能触发 mousedown 即在桌宠上）
  const onMouseDown = async (e: MouseEvent) => {
    if (!engine) return
    const { x, y } = toCanvas(e.clientX, e.clientY)
    // 先让引擎判断是否点在桌宠矩形内（避免点空白也触发拖拽）
    if (!engine.isPointInPet(x, y)) return
    engine.handleMouseDown(x, y)
    // 拖拽中强制上报最新位置，保证 Rust 穿透跟随
    reportBounds(true)
    try {
      await petWindow.startDragging()
    } catch {
      // 非 Tauri 环境忽略
    }
  }

  const onMouseMove = (e: MouseEvent) => {
    if (!engine) return
    const { x, y } = toCanvas(e.clientX, e.clientY)
    engine.handleMouseMove(x, y)
  }

  const onMouseUp = () => {
    engine?.handleMouseUp()
  }

  // Rust 巡逻犬检测到左键松开（穿透/窗口外 mouseup 不触发时）的兜底通知
  // 收到后调用 engine.handleMouseUp 切换到 idle/fall 状态
  let unlistenDragReleased: (() => void) | null = null
  listen('pet-drag-released', () => {
    engine?.handleMouseUp()
  }).then((un) => {
    unlistenDragReleased = un
  })

  window.addEventListener('mousedown', onMouseDown)
  window.addEventListener('mousemove', onMouseMove)
  window.addEventListener('mouseup', onMouseUp)

  // 窗口大小变化时更新 Canvas + 引擎边界
  const onResize = () => {
    if (!canvas || !engine) return
    canvas.width = window.innerWidth
    canvas.height = window.innerHeight
  }
  window.addEventListener('resize', onResize)

  // 清理
  onBeforeUnmount(() => {
    window.removeEventListener('mousedown', onMouseDown)
    window.removeEventListener('mousemove', onMouseMove)
    window.removeEventListener('mouseup', onMouseUp)
    window.removeEventListener('resize', onResize)
    unlistenDragReleased?.()
    engine?.stop()
  })
})

onBeforeUnmount(() => {
  engine?.stop()
})
</script>

<template>
  <canvas ref="canvasRef" class="pet-canvas" />
</template>

<style scoped>
.pet-canvas {
  display: block;
  width: 100vw;
  height: 100vh;
  /* 像素风保真 */
  image-rendering: pixelated;
  image-rendering: crisp-edges;
}
</style>

<style>
/*
 * 桌宠窗口全局：强制透明背景，无溢出。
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
