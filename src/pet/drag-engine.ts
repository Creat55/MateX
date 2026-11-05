/**
 * 桌面伴侣交互引擎（独立模块，便于调试）。
 *
 * 从 Pet.vue 抽离的所有鼠标交互逻辑：
 *  1. 鼠标穿透控制（前端主导 + Rust AABB 粗判驱动）
 *  2. 左键拖拽窗口（命中验证 → startDragging）
 *  3. 中键旋转模型（俯仰 + 偏航）
 *  4. 视线追踪（mousemove → setLookAt）
 *  5. 与 Rust 巡逻线程的双向通信（updatePetHover + 事件监听）
 *
 * 架构：
 *  - Rust 巡逻线程用 Win32 GetCursorPos + AABB 粗判光标进出模型矩形
 *  - emit pet-cursor-enter / pet-cursor-leave 事件驱动前端 raycast 精判
 *  - 前端命中后 setIgnoreCursorEvents(false) 关穿透，接收 mousedown
 *  - mousedown 命中验证通过 → startDragging 原生拖拽窗口
 *  - mouseup 开穿透 + 保存窗口位置
 *
 * 用法：
 *   const engine = createDragEngine(vrmHandle, petWindow)
 *   engine.setup()              // onMounted 时调用
 *   engine.reportModelRect()    // 模型加载/窗口尺寸变化后调用
 *   engine.destroy()            // onBeforeUnmount 时调用
 */

import * as THREE from 'three'
import { listen } from '@tauri-apps/api/event'
import { cursorPosition, type Window } from '@tauri-apps/api/window'
import {
  setLookAt,
  hitTestVrmModel,
  type VrmSceneHandle,
} from '@/pet/vrm-sdk'
import { updatePetHover, savePetPosition } from '@/api'

// =====================================================================
//  采样参数
// =====================================================================

/**
 * hover 检测边缘采样半径（像素）。
 * 发丝、薄布料边缘三角形稀疏，单点射线易从缝隙穿过误判未命中。
 * 中心 + 上下左右 ±3px 共 5 点取或，边缘 3px 内都算命中。
 */
const EDGE_SAMPLE_PX = 3
/** mousedown 拖拽验证的扩展采样半径（像素），4 角 ±10px */
const DRAG_SAMPLE_PX = 10

/** 中键旋转灵敏度（弧度/像素） */
const ROTATE_SENSITIVITY = 0.01
/** 俯仰角限制（弧度），避免翻转到头顶下方 */
const PITCH_LIMIT = Math.PI / 3

// =====================================================================
//  类型定义
// =====================================================================

/** 模型在窗口客户区的 2D 矩形（AABB，逻辑像素） */
interface ModelRect {
  x: number
  y: number
  width: number
  height: number
}

/** 交互引擎句柄 */
export interface DragEngine {
  /** 启动引擎：注册 Rust 事件监听 + 鼠标事件监听 */
  setup: () => void
  /** 销毁引擎：移除所有监听器 */
  destroy: () => void
  /** 重新计算并上报模型矩形（模型加载/窗口尺寸变化后调用） */
  reportModelRect: () => void
  /** 是否正在拖拽（外部查询用） */
  readonly isDragging: boolean
  /** 是否正在旋转（外部查询用） */
  readonly isRotating: boolean
}

// =====================================================================
//  实现
// =====================================================================

/**
 * 创建交互引擎。
 *
 * @param getHandle 获取当前 VRM 句柄的函数（句柄可能在模型切换时变化，用 getter 取最新值）
 * @param petWindow Tauri 窗口实例
 */
export function createDragEngine(
  getHandle: () => VrmSceneHandle | null,
  petWindow: Window,
): DragEngine {
  // ===== 状态 =====
  /** 上次上报的 hover 状态（去重，避免重复 setIgnoreCursorEvents） */
  let lastHoverState = false
  /** 是否正在拖拽窗口（前端主导，Rust 仅兜底清除 mouseup 丢失场景） */
  let dragging = false
  /** 是否正在中键旋转模型 */
  let rotating = false

  // ===== 中键旋转快照 =====
  let rotateStartX = 0
  let rotateStartY = 0
  let rotateStartUserX = 0
  /** 按下中键时 scene.rotation.y 的快照（含 vrm-loader 对 VRM 0.x 设的 Math.PI 基础朝向） */
  let rotateStartSceneY = 0

  // ===== 事件取消监听器 =====
  const unlistenCbs: Array<() => void> = []

  // =====================================================================
  //  命中检测
  // =====================================================================

  /**
   * 中心 + 四周 5 点采样命中检测。
   * 用于 hover 检测和拖拽验证的基础层。
   */
  function hitTestNearModel(handle: VrmSceneHandle, ndcX: number, ndcY: number): boolean {
    if (hitTestVrmModel(handle, ndcX, ndcY)) return true
    const dx = (EDGE_SAMPLE_PX / window.innerWidth) * 2
    const dy = (EDGE_SAMPLE_PX / window.innerHeight) * 2
    return (
      hitTestVrmModel(handle, ndcX + dx, ndcY) ||
      hitTestVrmModel(handle, ndcX - dx, ndcY) ||
      hitTestVrmModel(handle, ndcX, ndcY + dy) ||
      hitTestVrmModel(handle, ndcX, ndcY - dy)
    )
  }

  /**
   * 拖拽命中验证：hitTestNearModel（3px 5 点）+ 4 角 10px 采样。
   * mousedown 时调用一次，确保点击精度高于 hover 检测。
   */
  function hitTestForDrag(handle: VrmSceneHandle, ndcX: number, ndcY: number): boolean {
    if (hitTestNearModel(handle, ndcX, ndcY)) return true
    const dx = (DRAG_SAMPLE_PX / window.innerWidth) * 2
    const dy = (DRAG_SAMPLE_PX / window.innerHeight) * 2
    return (
      hitTestVrmModel(handle, ndcX + dx, ndcY + dy) ||
      hitTestVrmModel(handle, ndcX - dx, ndcY + dy) ||
      hitTestVrmModel(handle, ndcX + dx, ndcY - dy) ||
      hitTestVrmModel(handle, ndcX - dx, ndcY - dy)
    )
  }

  /** 客户区坐标 → NDC → 拖拽命中验证 */
  function hitTestAtClient(handle: VrmSceneHandle, clientX: number, clientY: number): boolean {
    const ndcX = (clientX / window.innerWidth) * 2 - 1
    const ndcY = -(clientY / window.innerHeight) * 2 + 1
    return hitTestForDrag(handle, ndcX, ndcY)
  }

  // =====================================================================
  //  模型矩形上报
  // =====================================================================

  /**
   * 计算模型在窗口客户区的 2D 矩形（AABB，用于 Rust 粗判）。
   * 用 idleBounds（世界坐标）投影到 NDC 再转屏幕坐标。
   */
  function computeModelScreenRect(): ModelRect | null {
    const handle = getHandle()
    if (!handle || !handle.vrm || !handle.idleBounds || !handle.cameraFit) return null
    const bounds = handle.idleBounds
    // 世界坐标 → NDC → 屏幕坐标
    const min = bounds.min.clone().project(handle.camera)
    const max = bounds.max.clone().project(handle.camera)
    // NDC (-1..1) → 屏幕坐标 (0..w/h)
    const w = window.innerWidth
    const h = window.innerHeight
    const x1 = ((min.x + 1) / 2) * w
    const y1 = ((-max.y + 1) / 2) * h // max.y 对应屏幕上方（y 更小）
    const x2 = ((max.x + 1) / 2) * w
    const y2 = ((-min.y + 1) / 2) * h // min.y 对应屏幕下方（y 更大）
    return {
      x: Math.min(x1, x2),
      y: Math.min(y1, y2),
      width: Math.abs(x2 - x1),
      height: Math.abs(y2 - y1),
    }
  }

  /** 重新计算并上报模型矩形（模型加载/窗口尺寸变化后调用） */
  function reportModelRect(): void {
    const rect = computeModelScreenRect()
    if (!rect) return
    updatePetHover(lastHoverState, dragging, rect).catch(() => {})
  }

  // =====================================================================
  //  Rust 巡逻线程事件处理
  // =====================================================================

  /**
   * 前端收到 Rust "pet-cursor-enter" 事件后：raycast 精判是否关穿透。
   * Rust 已 AABB 粗判光标在模型矩形内，这里做三角形级精确验证。
   */
  async function onCursorEnter(): Promise<void> {
    const handle = getHandle()
    if (!handle || !handle.vrm || dragging || rotating) return
    try {
      const cursor = await cursorPosition()
      const innerPos = await petWindow.innerPosition()
      const sf = await petWindow.scaleFactor()
      const clientX = (cursor.x - innerPos.x) / sf
      const clientY = (cursor.y - innerPos.y) / sf
      const w = window.innerWidth
      const h = window.innerHeight
      let hover = false
      if (clientX >= 0 && clientX <= w && clientY >= 0 && clientY <= h) {
        const ndcX = (clientX / w) * 2 - 1
        const ndcY = -(clientY / h) * 2 + 1
        hover = hitTestNearModel(handle, ndcX, ndcY)
      }
      if (hover && !lastHoverState) {
        lastHoverState = true
        await petWindow.setIgnoreCursorEvents(false)
        updatePetHover(true, false).catch(() => {})
      }
    } catch {
      // 非 Tauri 环境忽略
    }
  }

  /**
   * 前端收到 Rust "pet-cursor-leave" 事件后：直接开穿透。
   */
  async function onCursorLeave(): Promise<void> {
    if (dragging || rotating) return
    if (lastHoverState) {
      lastHoverState = false
      await petWindow.setIgnoreCursorEvents(true)
      updatePetHover(false, false).catch(() => {})
    }
  }

  /**
   * 拖拽兜底：Rust 巡逻线程检测到左键松开（前端 mouseup 可能丢失，
   * 如窗口移到屏幕边缘）时 emit "pet-drag-released"。
   * 前端清除 dragging + 开穿透 + 保存位置。
   */
  async function onDragReleased(): Promise<void> {
    if (!dragging) return
    dragging = false
    lastHoverState = false
    await petWindow.setIgnoreCursorEvents(true).catch(() => {})
    updatePetHover(false, false).catch(() => {})
    try {
      const pos = await petWindow.outerPosition()
      savePetPosition(pos.x, pos.y).catch(() => {})
    } catch {
      // 非 Tauri 环境忽略
    }
  }

  // =====================================================================
  //  鼠标事件处理
  // =====================================================================

  const onMouseDown = async (e: MouseEvent) => {
    const handle = getHandle()
    if (!handle || !handle.vrm) return

    if (e.button === 1) {
      // 中键：启动模型旋转（仅按下点在模型上时，与左键拖拽语义一致）
      if (!hitTestAtClient(handle, e.clientX, e.clientY)) return
      e.preventDefault()
      rotating = true
      rotateStartX = e.clientX
      rotateStartY = e.clientY
      rotateStartUserX = handle.userRotation.x
      rotateStartSceneY = handle.vrm.scene.rotation.y
      return
    }

    if (e.button === 0) {
      // 左键：raycast 二次验证命中模型后启动原生拖拽
      // hover 检测已关穿透，mousedown 才能到达这里
      if (!hitTestAtClient(handle, e.clientX, e.clientY)) return
      dragging = true
      // 拖拽期间强制不穿透（防止 startDragging 期间 hover 检测误开穿透）
      lastHoverState = true
      await petWindow.setIgnoreCursorEvents(false).catch(() => {})
      updatePetHover(true, true).catch(() => {})
      try {
        await petWindow.startDragging()
      } catch {
        // 非 Tauri 环境忽略
      }
    }
  }

  const onMouseMove = (e: MouseEvent) => {
    const handle = getHandle()
    if (!handle || !handle.vrm) return

    // 中键拖拽旋转：水平移动 → 偏航（Y），垂直移动 → 俯仰（X）
    if (rotating) {
      const dx = e.clientX - rotateStartX
      const dy = e.clientY - rotateStartY
      handle.userRotation.x = Math.max(
        -PITCH_LIMIT,
        Math.min(PITCH_LIMIT, rotateStartUserX + dy * ROTATE_SENSITIVITY),
      )
      handle.vrm.scene.rotation.y = rotateStartSceneY + dx * ROTATE_SENSITIVITY
      return
    }

    // 视线追踪：屏幕坐标 → NDC → 世界坐标（z=0 平面）
    const ndcX = (e.clientX / window.innerWidth) * 2 - 1
    const ndcY = -(e.clientY / window.innerHeight) * 2 + 1
    const raycaster = new THREE.Raycaster()
    raycaster.setFromCamera(new THREE.Vector2(ndcX, ndcY), handle.camera)
    const plane = new THREE.Plane(new THREE.Vector3(0, 0, 1), 0)
    const target = new THREE.Vector3()
    raycaster.ray.intersectPlane(plane, target)
    if (target) {
      setLookAt(handle.vrm, target.x, target.y, target.z)
    }
  }

  const onMouseUp = (e: MouseEvent) => {
    if (e.button === 1) {
      rotating = false
      return
    }
    if (e.button === 0 && dragging) {
      // 左键松开：清除拖拽 + 开穿透 + 保存位置
      dragging = false
      lastHoverState = false
      petWindow.setIgnoreCursorEvents(true).catch(() => {})
      updatePetHover(false, false).catch(() => {})
      // 异步取窗口位置并保存
      petWindow.outerPosition().then((pos) => {
        savePetPosition(pos.x, pos.y).catch(() => {})
      }).catch(() => {})
    }
  }

  // 阻止中键默认行为（浏览器自动滚动）
  const onAuxclick = (e: MouseEvent) => e.preventDefault()
  const onWheel = (e: WheelEvent) => {
    if (rotating) e.preventDefault()
  }

  // =====================================================================
  //  生命周期
  // =====================================================================

  function setup(): void {
    // Rust 巡逻线程 AABB 粗判事件
    const unlistenEnter = listen('pet-cursor-enter', () => {
      void onCursorEnter()
    })
    const unlistenLeave = listen('pet-cursor-leave', () => {
      void onCursorLeave()
    })
    const unlistenReleased = listen('pet-drag-released', () => {
      void onDragReleased()
    })

    // 鼠标事件
    window.addEventListener('mousedown', onMouseDown)
    window.addEventListener('mousemove', onMouseMove)
    window.addEventListener('mouseup', onMouseUp)
    window.addEventListener('auxclick', onAuxclick)
    window.addEventListener('wheel', onWheel, { passive: false })

    unlistenCbs.push(() => {
      void unlistenEnter.then((un) => un())
      void unlistenLeave.then((un) => un())
      void unlistenReleased.then((un) => un())
      window.removeEventListener('mousedown', onMouseDown)
      window.removeEventListener('mousemove', onMouseMove)
      window.removeEventListener('mouseup', onMouseUp)
      window.removeEventListener('auxclick', onAuxclick)
      window.removeEventListener('wheel', onWheel)
    })
  }

  function destroy(): void {
    unlistenCbs.splice(0).forEach((cb) => cb())
  }

  return {
    setup,
    destroy,
    reportModelRect,
    get isDragging() { return dragging },
    get isRotating() { return rotating },
  }
}
