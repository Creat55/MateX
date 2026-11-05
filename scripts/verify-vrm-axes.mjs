import * as THREE from 'three'

const deg = (r) => (r * 180 / Math.PI).toFixed(1)
const fmt = (v) => `(${v.x.toFixed(2)}, ${v.y.toFixed(2)}, ${v.z.toFixed(2)})`

// ============ 1. 头 Z+ 旋转：头顶(+Y) 往哪边倒？ ============
{
  const q = new THREE.Quaternion().setFromEuler(new THREE.Euler(0, 0, 0.3, 'XYZ'))
  const top = new THREE.Vector3(0, 1, 0).applyQuaternion(q)
  console.log('1. head Z+0.3: 头顶方向 =', fmt(top), top.x < 0 ? '→ 倒向 -X = 模型右侧（相机视角左侧）' : '→ 倒向 +X = 模型左侧')
}

// ============ 2. rightUpperArm Z-0.9：右臂(-X) 往哪走？ ============
{
  const q = new THREE.Quaternion().setFromEuler(new THREE.Euler(0, 0, -0.9, 'XYZ'))
  const arm = new THREE.Vector3(-1, 0, 0).applyQuaternion(q)
  console.log('2. rightUpperArm Z-0.9: 右臂方向 =', fmt(arm), arm.y > 0 ? '→ 上举 ✓' : '→ 下放')
}

// ============ 3. rightLowerArm X-1.4（父骨骼 identity）：小臂方向变吗？ ============
{
  const q = new THREE.Quaternion().setFromEuler(new THREE.Euler(-1.4, 0, 0, 'XYZ'))
  const fore = new THREE.Vector3(-1, 0, 0).applyQuaternion(q)
  console.log('3. rightLowerArm X-1.4: 小臂方向 =', fmt(fore), Math.abs(fore.x + 1) < 0.01 ? '→ 方向不变 = 纯扭转！（旧库当肘弯用，根本性错误）' : '→ 方向变了')
}

// ============ 4. 肘弯的正确轴：rightLowerArm Z-1.0 → 小臂应向上 ============
{
  const q = new THREE.Quaternion().setFromEuler(new THREE.Euler(0, 0, -1.0, 'XYZ'))
  const fore = new THREE.Vector3(-1, 0, 0).applyQuaternion(q)
  console.log('4. rightLowerArm Z-1.0: 小臂方向 =', fmt(fore), fore.y > 0.5 ? '→ 手上抬 = 肘弯 ✓' : '')
}

// ============ 5. 方向对齐法（arm helper）：目标方向是否精确达成 ============
function armQuats(side, upperDir, foreDir) {
  const rest = new THREE.Vector3(side === 'left' ? 1 : -1, 0, 0)
  const qUpper = new THREE.Quaternion().setFromUnitVectors(rest, upperDir.clone().normalize())
  const foreLocal = foreDir.clone().normalize().applyQuaternion(qUpper.clone().invert())
  const qLower = new THREE.Quaternion().setFromUnitVectors(rest, foreLocal)
  return { rest, qUpper, qLower }
}
{
  // 场景 A：挥手 —— 右上臂 外0.6/上0.8，右小臂 内收向上
  const upper = new THREE.Vector3(-0.6, 0.8, 0)
  const fore = new THREE.Vector3(0.2, 1, 0.1)
  const { rest, qUpper, qLower } = armQuats('right', upper, fore)
  const upperWorld = rest.clone().applyQuaternion(qUpper)
  const foreWorld = rest.clone().applyQuaternion(qLower).applyQuaternion(qUpper)
  // 注意组合顺序：world = qUpper * qLower * rest
  const foreWorld2 = rest.clone().applyQuaternion(qUpper.clone().multiply(qLower))
  console.log('5A. 上臂达成:', fmt(upperWorld), '目标:', fmt(upper.clone().normalize()))
  console.log('5A. 小臂达成:', fmt(foreWorld2), '目标:', fmt(fore.clone().normalize()))
}
{
  // 场景 B：捂脸 —— 左上臂 前0.9/下0.3，左小臂 上1/后-0.4（手到脸）
  const upper = new THREE.Vector3(0.15, -0.35, 0.92)
  const fore = new THREE.Vector3(0.1, 0.95, -0.3)
  const { rest, qUpper, qLower } = armQuats('left', upper, fore)
  const foreWorld = rest.clone().applyQuaternion(qUpper.clone().multiply(qLower))
  console.log('5B. 小臂达成:', fmt(foreWorld), '目标:', fmt(fore.clone().normalize()))
}
{
  // 场景 C：跑步摆臂 —— 右臂 前摆（前0.8/下0.6），小臂 上弯（上0.9/前0.4）
  const upper = new THREE.Vector3(-0.1, -0.6, 0.8)
  const fore = new THREE.Vector3(0, 0.9, 0.4)
  const { rest, qUpper, qLower } = armQuats('right', upper, fore)
  const foreWorld = rest.clone().applyQuaternion(qUpper.clone().multiply(qLower))
  console.log('5C. 小臂达成:', fmt(foreWorld), '目标:', fmt(fore.clone().normalize()))
}

// ============ 6. 腿：upperLeg X- = 前抬？ lowerLeg X+ = 后弯？ ============
{
  const qUp = new THREE.Quaternion().setFromEuler(new THREE.Euler(-0.8, 0, 0, 'XYZ'))
  const thigh = new THREE.Vector3(0, -1, 0).applyQuaternion(qUp)
  console.log('6. upperLeg X-0.8: 大腿方向 =', fmt(thigh), thigh.z > 0 ? '→ 前抬 ✓' : '→ 后抬')
  const qLo = new THREE.Quaternion().setFromEuler(new THREE.Euler(0.8, 0, 0, 'XYZ'))
  const calf = new THREE.Vector3(0, -1, 0).applyQuaternion(qUp.clone().multiply(qLo))
  console.log('6. +lowerLeg X+0.8: 小腿方向 =', fmt(calf), calf.z < 0 ? '→ 后弯（屈膝）✓' : '→ 前踢')
}
