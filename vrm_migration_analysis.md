# Live2D → 3D VRM 桌宠迁移可行性分析报告

> 分析对象：MateX 桌面伴侣模块（`src/views/Pet.vue` + `src-tauri/src/pet/`）
> 参考对象：MateEngine（Steam 已上架，基于 VRM 的开源桌面伴侣）
> 分析时间：2026-07-24
> 用途：评估用 three.js + @pixiv/three-vrm 替换现有 Live2D 渲染层的可行性、难度与步骤

---

## 1. 背景与动机

| 维度 | 现状（Live2D） | 目标（3D VRM） |
|---|---|---|
| **技术** | PixiJS v6 + pixi-live2d-display + Cubism Core（专有） | Three.js + @pixiv/three-vrm（全 MIT） |
| **模型格式** | `.moc3` + 纹理 + `.model3.json`（Cubism 专有，闭源编辑器） | `.vrm`（基于 glTF 2.0 开放标准） |
| **模型来源** | 仅 Hiyori 一套，商用需授权 | VRoid Hub 海量免费模型，用户可用 VRoid Studio 自制 |
| **授权成本** | Live2D Cubism Core 专有许可，商用有风险 | VRM 格式完全开放，three-vrm 是 MIT |
| **表现力** | 2D 平面贴图变形，无真实 3D 空间 | 真 3D 骨骼 + 物理 + 表情 + 视线追踪 |
| **动作生态** | 需 Cubism Editor 制作，门槛高 | Mixamo 海量免费 BVH + VRMA 动画，社区丰富 |
| **AI 动作生成** | 参数曲线编译（已实现） | 骨骼旋转关键帧（需重新设计） |

**核心动机**：摆脱 Live2D 专有生态束缚，拥抱 VRM 开放标准，获得更丰富的模型来源和更强的表现力。

---

## 2. 参考对象：MateEngine

| 维度 | 结论 |
|---|---|
| **定位** | 轻量级 VRM 桌面伴侣，Desktop Mate 的免费开源替代品 |
| **平台** | Steam 已上架，Windows |
| **开源** | 是（MIT 许可，GitHub 仓库 `xqgGit/Mate-Engine`） |
| **功能** | 自定义 VRM 模型加载、空闲动画、拖拽、舞蹈、低资源占用、模组支持 |
| **技术栈** | 推测为 Unity 或 Web 技术（仓库需登录查看，无法确认细节） |
| **参考价值** | 证明 VRM 桌宠产品形态成立，功能集可对标 |

---

## 3. 技术栈对比

### 3.1 渲染层

| 类别 | 现状 | 目标 | 备注 |
|---|---|---|---|
| **渲染引擎** | PixiJS v6.5.10（2D WebGL） | Three.js r180+（3D WebGL/WebGPU） | 成熟度极高，文档完善 |
| **模型加载** | pixi-live2d-display `Live2DModel.from()` | GLTFLoader + VRMLoaderPlugin | three-vrm 标准流程 |
| **材质** | Cubism 专有材质 | MToonMaterial（卡通着色）+ PBR | three-vrm 内置 MToon |
| **物理** | 无（Live2D 靠手动关键帧） | VRMSpringBone（头发/裙摆自动物理） | three-vrm 内置，免开发 |
| **表情** | ParamMouthForm 等参数手动驱动 | VRM BlendShape（标准化预设：happy/angry/sad/surprised/relaxed） | API 更友好 |
| **视线追踪** | 无 | VRMLookAt（自动看向鼠标/相机） | three-vrm 内置 |
| **许可** | Cubism Core 专有 + pixi-live2d-display MIT | three.js MIT + three-vrm MIT | 全 MIT，商用无忧 |

### 3.2 动作系统

| 类别 | 现状 | 目标 | 难度 |
|---|---|---|---|
| **内置动作** | motion_defs.rs 硬编码 Cubism 参数曲线 | VRMA 动画文件 / BVH 重定向 | 中 |
| **动作格式** | `.motion3.json`（Cubism 4 贝塞尔曲线 + 参数） | `.vrma`（VRM 1.0 动画）/ `.bvh`（需重定向） | 中 |
| **AI 生成动作** | motion_api.rs：AI 输出归一化参数曲线 → 编译为 Cubism 参数 | 需重新设计：AI 输出骨骼旋转关键帧 → 编译为 VRMA/动画片段 | **极高** |
| **动作播放** | `live2dModel.motion(group, index, priority)` | AnimationMixer + AnimationClip / VRM Animation binding | 中 |

### 3.3 可复用层（无需改动）

| 模块 | 文件 | 复用原因 |
|---|---|---|
| **窗口管理** | `src-tauri/src/lib.rs`（pet 窗口创建、透明、穿透、拖拽） | 与渲染技术无关，纯 Win32/Tauri |
| **穿透巡逻** | `src-tauri/src/patrol.rs`（鼠标穿透检测、全屏隐藏） | 与渲染技术无关 |
| **可见性控制** | `PetUserVisible` AtomicBool + 托盘菜单 + About 开关 | 与渲染技术无关 |
| **聊天服务** | `src-tauri/src/pet/chat.rs` + `provider.rs` | AI 对话逻辑与渲染无关，emotion 映射可扩展 |
| **插件 ABI** | `src-tauri/src/pet/host.rs`（`request_pet_motion` C ABI） | 插件调用接口不变，只需放宽 motion_name 校验 |
| **配置持久化** | `settings.json` 的 `pet` 字段 | PetConfig 结构微调（model_name 指向 .vrm） |
| **全屏检测** | lib.rs 中 foreground fullscreen 检测 | 与渲染无关 |
| **i18n** | lang 文件 | 仅需更新少量文案 |

### 3.4 需重写层

| 模块 | 现状文件 | 改动范围 |
|---|---|---|
| **前端 SDK 加载** | `src/pet/live2d-sdk.ts` | 全部重写为 three-vrm-sdk.ts |
| **前端渲染组件** | `src/views/Pet.vue` | 渲染部分重写，窗口/拖拽逻辑保留 |
| **模型加载** | `get_pet_model_url` 返回 model3.json 路径 | 改为返回 .vrm 文件路径 |
| **资源同步** | `motion_store.rs` sync_model_resources | 改为同步 .vrm 单文件（更简单） |
| **动作存储** | `motion_store.rs`（motion3.json + model3.json 合并） | 改为 VRMA/BVH 动画文件管理 |
| **动作定义** | `motion_defs.rs`（硬编码 Cubism 曲线） | 改为内置 VRMA 动画文件清单 |
| **AI 动作生成** | `motion_api.rs` + `motion_doc.rs` | **核心重写**：骨骼动画编译器 |
| **能力查询** | `motion_store.rs` MotionCapabilities | 字段调整 |

---

## 4. 架构总览

### 4.1 当前架构（Live2D）

```
┌─────────────────────────────────────────────────────────┐
│  Pet.vue（前端渲染窗口）                                  │
│  PixiJS Application + Live2DModel.from(model3.json)      │
│  live2dModel.motion(group, index) 播放动作                │
└────────────────────────┬────────────────────────────────┘
                         │ petasset:// 协议加载
┌────────────────────────▼────────────────────────────────┐
│  src-tauri/src/pet/                                      │
│  motion_store.rs: model3.json 合并 + motion3.json 管理    │
│  motion_api.rs: AI 生成 Cubism 参数曲线动作               │
│  motion_doc.rs: 贝塞尔曲线编译器                          │
│  motion_defs.rs: 内置动作定义（Hiyori 专用参数）          │
│  chat.rs: AI 聊天 → emotion → motion_name                │
│  host.rs: 插件 C ABI → emit pet-motion-request           │
└──────────────────────────────────────────────────────────┘
```

### 4.2 目标架构（VRM）

```
┌─────────────────────────────────────────────────────────┐
│  Pet.vue（前端渲染窗口）                                  │
│  Three.js Scene + GLTFLoader + VRMLoaderPlugin           │
│  AnimationMixer.play(clip) 播放骨骼动画                   │
│  VRMSpringBone 自动物理 / VRMLookAt 视线追踪              │
│  VRMBlendShape 表情控制                                   │
└────────────────────────┬────────────────────────────────┘
                         │ petasset:// 协议加载 .vrm
┌────────────────────────▼────────────────────────────────┐
│  src-tauri/src/pet/                                      │
│  vrm_store.rs: .vrm 文件管理 + VRMA 动画清单              │
│  vrm_motion_api.rs: AI 生成骨骼动画（重设计）             │
│  vrm_motion_doc.rs: 骨骼旋转关键帧编译器                  │
│  vrm_motion_defs.rs: 内置 VRMA 动作文件清单              │
│  chat.rs: AI 聊天 → emotion → motion_name（复用）        │
│  host.rs: 插件 C ABI（复用，放宽校验）                    │
└──────────────────────────────────────────────────────────┘
```

---

## 5. 实现难度评估

### 5.1 难度分级

| 模块 | 难度 | 说明 |
|---|---|---|
| 前端 Three.js 渲染管线搭建 | ★★☆☆☆ | Three.js 极成熟，three-vrm 官方示例完整，照搬 basic.html 即可起步 |
| VRM 模型加载 + MToon 材质 | ★★☆☆☆ | GLTFLoader + VRMLoaderPlugin 标准流程，10 行代码 |
| SpringBone 物理 + LookAt | ★☆☆☆☆ | three-vrm 内置，加载后自动生效，零开发 |
| 透明窗口 + 拖拽适配 | ★★☆☆☆ | 现有 Win32 逻辑复用，仅需调整模型矩形计算（3D 包围盒 vs 2D bounds） |
| 内置动作播放（VRMA/BVH） | ★★★☆☆ | VRMA 生态不成熟，需从 Mixamo 下载 BVH 并用工具重定向为 VRM 兼容格式 |
| BlendShape 表情驱动 | ★★☆☆☆ | three-vrm 提供 `vrm.expressionManager.setValue()`，API 清晰 |
| 聊天 emotion → 表情/动作映射 | ★★☆☆☆ | 现有 chat.rs 复用，emotion 映射表扩展即可 |
| **AI 动作生成（骨骼动画编译器）** | ★★★★★ | **最大挑战**，详见 5.2 |
| 模型资源管理简化 | ★☆☆☆☆ | .vrm 是单文件，比 model3.json + moc3 + textures 简单得多 |
| 性能优化（常驻渲染） | ★★★☆☆ | 3D 渲染比 2D 贵，需 LOD / 降帧 / 空闲休眠策略 |

### 5.2 AI 动作生成的范式差异（核心难点）

**Live2D（现有）**：
- 模型参数是扁平的标量（ParamAngleY: -30~30, ParamMouthForm: -1~1）
- AI 输出归一化值 `[-1, 1]`，编译器线性映射到参数范围
- 关键帧 = `(时间, 标量值)`，贝塞尔曲线插值
- 校验简单：起止值 = base，中间非零

**3D VRM（目标）**：
- 骨骼是层级旋转（hip → spine → chest → neck → head），父骨骼旋转影响子骨骼
- 每根骨骼是 3D 旋转（四元数或欧拉角 XYZ）
- AI 需要理解人形骨骼的运动学约束（膝盖只能弯一个方向、肘关节限位等）
- 关键帧 = `(时间, Quaternion)`，需要处理旋转插值（SLERP）
- 校验极难：如何判断 AI 生成的骨骼旋转"不穿模"、"不反人类关节"？

**可行路径**：
1. **放弃 AI 生成骨骼动画**（推荐 MVP）：改为 AI 从预置动作库中选择/混合动作，而非从零生成
2. **AI 生成简化版骨骼动画**：限制为上半身 + 预设关节子集，结合 IK 约束
3. **AI 生成 VRMA 格式**：VRM 1.0 的 VRMA 动画格式标准化了 humanoid 轨道，但生态薄弱

---

## 6. 实现步骤

### 阶段一：基础渲染验证（MVP）

**目标**：在现有 Tauri 透明窗口中用 Three.js 加载一个 VRM 模型并显示

1. 安装依赖：`npm install three @pixiv/three-vrm`
2. 新建 `src/pet/vrm-sdk.ts`：初始化 Three.js Scene/Camera/Renderer
3. 新建 `src/views/PetVrm.vue`（或改造 Pet.vue）：用 GLTFLoader + VRMLoaderPlugin 加载 .vrm
4. 准备一个测试 VRM 模型放入 `src-tauri/resources/pet/models/`
5. 改造 `get_pet_model_url` 返回 .vrm 路径
6. 验证：透明背景渲染、SpringBone 自动物理、LookAt 看向鼠标

### 阶段二：动作 + 表情系统

**目标**：播放内置动作，驱动 BlendShape 表情

1. 从 Mixamo 下载 5-8 个基础动作 BVH（idle/wave/nod/shake/dance/...）
2. 用 VRM 重定向工具（VRM Addon for Blender 或 `@pixiv/three-vrm-animation` 的 BVH loader）转换为 VRM 兼容动画
3. 新建 `vrm_motion_defs.rs`：内置动作清单（文件名 + 显示名 + emotion 映射）
4. 前端用 AnimationMixer 加载并播放动画片段
5. 实现 BlendShape 表情：happy/angry/sad/surprised/relaxed/neutral
6. 聊天 emotion → 表情 + 动作联动

### 阶段三：配置与集成

**目标**：完整替换 Live2D，接入现有配置系统

1. PetConfig 调整：`model_name` 指向 .vrm 文件名
2. 模型选择器：扫描 resources/pet/models/*.vrm
3. 资源同步：`sync_model_resources` 简化为复制单个 .vrm 文件
4. 删除 Live2D 相关代码：live2d-sdk.ts / motion_doc.rs / motion_defs.rs / motion_store.rs 的 Cubism 部分
5. 更新 i18n 文案
6. 性能优化：空闲时降帧至 15fps，交互时恢复 60fps

### 阶段四：AI 动作生成（可选，高风险）

**目标**：恢复 AI 自然语言生成动作的能力

1. 设计新的 AI 动作 spec 格式（骨骼级关键帧）
2. 实现骨骼动画编译器 + 安全校验器（关节限位、穿模检测）
3. 或者降级方案：AI 从动作片段库中选择 + 参数化混合（速度/幅度）

---

## 7. 信心评估

| 模块 | 信心 | 理由 |
|---|---|---|
| Three.js + three-vrm 渲染 | **90%** | 官方示例完整，API 清晰，社区活跃 |
| VRM 模型加载 + 材质 + 物理 | **95%** | three-vrm 一站式解决，几乎零开发量 |
| 透明窗口 + 拖拽迁移 | **85%** | 现有 Win32 逻辑成熟，3D 包围盒计算需调试 |
| 内置动作播放 | **70%** | BVH→VRM 重定向工具有坑，VRMA 生态薄弱 |
| BlendShape 表情 | **90%** | three-vrm API 标准，预设表情开箱即用 |
| 聊天系统复用 | **95%** | 与渲染无关，emotion 映射表微调 |
| **AI 骨骼动画生成** | **30%** | 范式跳跃过大，关节约束/穿模检测极难，建议 MVP 阶段降级为"动作选择" |
| 整体 MVP 达成 | **75%** | 阶段一至三可控，阶段四是研究性工作 |

**总体结论**：基础迁移（渲染 + 模型 + 内置动作 + 表情 + 聊天）信心较高，可在一到两周内完成 MVP。**AI 动作生成是唯一的高风险项**，建议先以"预置动作库 + AI 选择"替代，待 MVP 稳定后再研究骨骼动画生成。

---

## 8. 风险与对策

| 风险 | 影响 | 对策 |
|---|---|---|
| 3D 渲染性能开销高于 2D | 常驻桌宠可能多占 100-200MB 显存 | 空闲降帧 + 限制渲染分辨率 + 简单光照 |
| BVH→VRM 重定向工具链不成熟 | 动作可能穿模/错位 | 优先用 VRoid Studio 导出的 VRMA，或手动 Blender 调整 |
| VRMA 动画资源稀缺 | 内置动作数量受限 | Mixamo BVH 兜底，社区 VRMA 仓库补充 |
| AI 骨骼动画生成质量不可控 | 关节反人类/穿模 | MVP 阶段不做，改为 AI 选择预置动作 |
| three-vrm 大版本升级 breaking | API 可能变 | 锁定 three-vrm v3 + three r180 版本 |
| 用户自制 VRM 模型质量参差 | 模型可能缺骨骼/缺表情 | 加载时校验 humanoid + blendshape 完整性 |
| Tauri WebView2 WebGL 兼容性 | 老旧显卡可能不支持 WebGL2 | WebView2 基于 Chromium，WebGL2 覆盖率 95%+ |

---

## 9. 开源依赖清单

| 依赖 | 版本 | 许可 | 用途 |
|---|---|---|---|
| three | r180+ | MIT | 3D 渲染引擎 |
| @pixiv/three-vrm | v3.x | MIT | VRM 加载 + SpringBone + BlendShape + LookAt |
| @pixiv/three-vrm-animation | v3.x | MIT | VRMA 动画加载（可选） |

**全部 MIT 许可，商用无忧，无需像 Live2D Cubism Core 那样担心专有授权。**

---

## 10. 结论与建议

### 值得做

1. **VRM 是更开放、更有前途的标准**，摆脱 Live2D 专有锁定
2. **three-vrm 成熟度足够**，SpringBone/LookAt/BlendShape 开箱即用
3. **现有架构的可复用部分占 60%+**（窗口/聊天/插件/配置/穿透），迁移成本可控
4. **模型来源极大丰富**，VRoid Hub 海量免费模型

### 建议分阶段实施

- **阶段一至三（MVP）**：信心 75%，建议立即启动，目标是"能用 VRM 模型 + 内置动作 + 表情 + 聊天"替换现有 Live2D
- **阶段四（AI 动作生成）**：信心 30%，建议 MVP 稳定后再研究，初期用"AI 选择预置动作"降级替代

### 交给我的执行信心

| 阶段 | 能否独立完成 | 说明 |
|---|---|---|
| 阶段一（渲染验证） | ✅ 能 | Three.js + three-vrm 标准流程，有官方示例参考 |
| 阶段二（动作表情） | ✅ 能 | 需用户提供/确认动作素材来源（Mixamo 下载或自制） |
| 阶段三（集成清理） | ✅ 能 | 常规工程工作 |
| 阶段四（AI 骨骼生成） | ⚠️ 需研究 | 范式差异大，需先做技术验证再承诺 |

**建议**：先启动阶段一做技术验证（加载一个 VRM 模型显示在透明窗口中），确认渲染性能和兼容性后再全面推进。
