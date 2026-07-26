# PromptSoul 开源项目深度分析报告

> 分析对象：`h:\work\MateX\promptsoul-main`
> 分析时间：2026-07-24
> 用途：评估替换 Mate8 现有 sprite 模块的可行性

---

## 1. 项目概述

| 维度 | 结论 |
|---|---|
| **项目定位** | Local-first AI Live2D NPC 原型（前后端一体的 Next.js 单体应用）。用户发消息→Node 后端返回 `{reply, emotion, mode}`→浏览器把 emotion 映射成 Live2D 动作；"动作工坊"还能用自然语言编译出安全可表达的新动作。 |
| **许可证** | 代码与文档：MIT（[LICENSE](file:///h:/work/MateX/promptsoul-main/LICENSE)，版权人 Yuki Shindo / promptwhisper contributors，2026）。**Hiyori 模型、Live2D Cubism Core、PixiJS、pixi-live2d-display 各受其原始许可证约束**，模型数据不进仓库。 |
| **成熟度** | 原型阶段（`package.json` 版本 0.2.0，private）。已具备完整的类型检查、单元测试、CI、Dependabot、安全策略、贡献指南、行为准则、开源发布清单。**无账号/鉴权/限流，仅绑定 127.0.0.1，禁止公网直暴**。 |
| **上游** | 基于 `shinshin86/live2d-add-motion-sample-web-ui` 扩展。 |
| **核心创新点** | 1) 不依赖 Cubism Editor，仅用 JSON 为现有 Live2D 参数追加动作；2) AI 动作生成器把模型参数"去标识化"为 `c01/c02…` 不透明控制项 + 语义名 + 归一化值，再独立校验器把 AI 输出编译回真实参数，整套流程严格沙箱化。 |

---

## 2. 技术栈表格

| 类别 | 名称 | 版本 | 用途 | 自研/三方 |
|---|---|---|---|---|
| **运行时** | Node.js | ≥22.0.0 | 服务端运行环境 | 三方 |
| **框架** | next | 16.2.10 | App Router + Node Route Handlers（**生产强制 webpack 构建器**） | 三方 |
| **UI 库** | react / react-dom | 19.2.7 | 页面渲染 | 三方 |
| **类型** | typescript | 5.9.3 | 严格模式（`strict: true`，`target: ES2022`） | 三方 |
| **TS 执行** | tsx | 4.23.1 | 直接跑 `scripts/*.ts` CLI 与 `node --test` 测试 | 三方 |
| **Live2D Core** | live2dcubismcore.min.js | CDN 固定版本 + SRI | Live2D Cubism 4 运行时（Cubism Core，**专有许可**） | 三方（CDN） |
| **渲染引擎** | pixi.js | 6.5.10 | WebGL 渲染层（**刻意锁在 v6**，因 v6 的 WebGL uniform sync 需要 CSP `unsafe-eval`） | 三方（CDN） |
| **Live2D 绑定** | pixi-live2d-display | 0.4.0 | 把 Cubism 4 模型挂到 PixiJS | 三方（CDN） |
| **大模型 SDK** | **无第三方 SDK** | — | 完全自研 OpenAI 兼容 Chat Completions 客户端（[provider-client.ts](file:///h:/work/MateX/promptsoul-main/lib/server/provider-client.ts) + [provider-request.ts](file:///h:/work/MateX/promptsoul-main/lib/server/provider-request.ts)），仅用 `fetch` + `AbortController` + `TextDecoder` | **自研** |
| **HTTP 边界** | 仅 `node:fs` / `node:crypto` / `node:stream` / `node:zlib` / `node:path` / `node:util` | Node 内置 | 模型 ZIP 解压、原子写、SHA256、flock 替代 | Node 内置 |
| **测试** | node:test（内置） | — | `npm test` 跑 `tests-node/*.test.ts` | Node 内置 |

**关键观察**：依赖列表极度精简——`dependencies` 只有 `next/react/react-dom` 三个，没有任何 Live2D/大模型相关 npm 包。Live2D 三件套全部走 CDN + SRI + CSP，源代码默认不打包 SDK 字节。这套"零运行时大依赖"的设计极大降低了供应链攻击面，但代价是离线部署需要自行托管 SDK。

**自研 vs 三方比例**：
- 三方库：Next.js / React / TypeScript / PixiJS / pixi-live2d-display / Cubism Core / Node 内置模块
- 自研：**大模型 Provider 客户端**（provider-client/request/store 三件套，~600 行）、**模型导入管线**（model-files/zip/setup/analysis/demo 五件套，~1800 行，含自研 ZIP 解压器）、**动作系统**（motion-api/authoring/generator/validator 四件套，~2500 行，含 AI 动作编译器）、**聊天服务**（chat-service.ts，~400 行）、**浏览器运行时**（assets/app.js，1345 行 IIFE）、**样式系统**（styles.css，36KB）

**估算**：自研代码约 6500+ 行（不含样式），三方库以 CDN 形式引入。自研比例约 **70%**，三方依赖 **30%**。

---

## 3. 架构总览

```
┌─────────────────────────────────────────────────────────────────────┐
│  浏览器（assets/app.js，IIFE 1345 行，零打包）                       │
│  ┌───────────────┐  ┌────────────────┐  ┌──────────────────────────┐ │
│  │ 聊天 UI       │  │ 动作工坊 UI     │  │ Live2D 舞台               │ │
│  │ → POST /api/chat│  │ → POST         │  │ PIXI.Application          │ │
│  │                │  │   /api/motions │  │  + Live2DModel.from()    │ │
│  │ emotion 映射    │  │   /generate    │  │  + motionManager          │ │
│  └───────────────┘  └────────────────┘  └──────────────────────────┘ │
└────────────────────────────────┬────────────────────────────────────┘
                                 │ fetch（同源）
┌────────────────────────────────▼────────────────────────────────────┐
│  Next.js Node Route Handlers（app/api/*/route.ts，全部 runtime=nodejs）│
│  chat · provider · status · motions/capabilities · motions/generate   │
│  motions/[motionId] (DELETE)                                          │
└────────────────────────────────┬────────────────────────────────────┘
                                 │
┌────────────────────────────────▼────────────────────────────────────┐
│  lib/server/（服务端独占，绝不被打包进浏览器）                         │
│  ┌──────────────────┐  ┌──────────────────┐  ┌─────────────────────┐ │
│  │ chat-service.ts   │  │ motion-api.ts    │  │ provider-* 三件套     │ │
│  │ · loadPersona     │  │ · generateMotion │  │ provider-store.ts   │ │
│  │ · validatePayload │  │ · deleteMotion   │  │  (进程内存 Key 快照) │ │
│  │ · demoReply       │  │ · capabilities   │  │ provider-request.ts │ │
│  │ · parseModelResp  │  │                  │  │  (loopback+同源校验) │ │
│  │ · buildChatMsgs   │  │                  │  │ provider-client.ts  │ │
│  └────────┬─────────┘  └────────┬─────────┘  │  (fetch+abort+JSON)  │ │
│           │                     │            └──────────┬──────────┘ │
│           │            ┌────────▼──────────────────────▼──────────┐   │
│           │            │ motion-authoring.ts（核心安全层 1500 行）  │   │
│           │            │ · loadModelProfile（参数范围/基础姿势）   │   │
│           │            │ · parseMotionSpec（严格 JSON 扫描器）     │   │
│           │            │ · compileSpec（归一化值→真实参数）       │   │
│           │            │ · authorMotion（原子写+注册 PromptSoul）  │   │
│           │            └────────┬─────────────────────────────────┘   │
│  ┌────────▼─────────┐  ┌────────▼─────────────────────────────────┐   │
│  │ motion-generator  │  │ model-* 四件套                           │   │
│  │ .ts（CLI 入口）   │  │ model-files（路径工具）                  │   │
│  │ · buildCurve      │  │ model-zip（自研 ZIP 解压器，无 yauzl）   │   │
│  │ · buildMotion     │  │ model-setup（导入模型→models/<name>）    │   │
│  └───────────────────┘  └──────────────────────────────────────────┘   │
└──────────────────────────────────────────────────────────────────────┘
                                 │
                ┌────────────────▼────────────────┐
                │  本机文件系统（Git 忽略）          │
                │  models/<name>/  模型工作副本      │
                │  model.config.json 当前模型指针    │
                │  motion-defs/generated/<model>/   │
                └──────────────────────────────────┘
```

**模块关系要点**：
- `app/api/*/route.ts` 只做薄薄一层 HTTP 适配（错误码映射、JSON 序列化、`runtime="nodejs"` 声明），所有业务在 `lib/server/*`。
- `chat-service.ts` 与 `motion-api.ts` 都依赖 `provider-client.ts → callChatCompletions`，但二者对 provider 输出的解析完全独立（chat 容错宽松，motion 严格沙箱）。
- `motion-authoring.ts` 是整个项目最重的文件（1506 行），同时承担：模型分析、spec 解析、参数编译、原子写入、删除回滚、跨进程锁。
- `motion-generator.ts` 与 `motion-authoring.ts` 共享 `MOTION_GROUP='PromptSoul'`、`FPS=30` 常量，前者负责"从 TS 定义批量编译内置动作"，后者负责"AI 生成单个动作"。

---

## 4. 动作系统详解

### 4.1 动作定义的完整数据结构

动作分两层：**归一化 spec（AI 输出格式）** 与 **编译后 motion3.json（Live2D 运行时格式）**。

**归一化 spec**（[motion-authoring.ts](file:///h:/work/MateX/promptsoul-main/lib/server/motion-authoring.ts)）：
```ts
interface NormalizedMotionSpec {
  id: string;          // promptsoul_ai_<12hex>
  name: string;        // 1-64 字符显示名
  duration: number;    // 0.5..8.0 秒
  fadeIn: number;      // 0.2..0.5 秒
  fadeOut: number;     // 0.2..0.5 秒
  curves: NormalizedCurveSpec[];  // 1-24 条曲线
}
interface NormalizedCurveSpec {
  control: string;     // c01..c9999（不透明 token，非真实参数 ID）
  keyframes: KeyframeSpec[];  // 3-24 个，time∈[0,duration] 严格递增，value∈[-1,1]
}
```

**编译后 motion3.json**（符合 Live2D Cubism 4 规范）：
```json
{
  "Version": 3,
  "Meta": {
    "Duration": 3.0, "Fps": 30, "Loop": false, "AreBeziersRestricted": true,
    "CurveCount": 15, "TotalSegmentCount": 84, "TotalPointCount": 99,
    "UserDataCount": 0, "TotalUserDataSize": 0
  },
  "Curves": [
    { "Target": "Parameter", "Id": "ParamAngleY",
      "Segments": [0,0, 1, 0.2,12, 0.6,-8, 0.4,10, ...] }
  ]
}
```

`Segments` 数组：前 2 个数是起点 `[time, value]`，之后每段以**类型标记**开头：`1`=贝塞尔（6 个数：c1t,c1v,c2t,c2v,t,v），`0`/`2`/`3`=线性/阶梯/反向阶梯（2 个数：t,v）。`buildCurve`（[motion-generator.ts](file:///h:/work/MateX/promptsoul-main/lib/server/motion-generator.ts)）用"三分点"自动估算贝塞尔控制柄：`delta=(right-left)/3`。

### 4.2 触发条件、参数、安全约束

**全局约束**：

| 常量 | 值 | 含义 |
|---|---|---|
| `MOTION_GROUP` | `'PromptSoul'` | 唯一允许的 AI 写入组（绝不写 `Action`/`Idle`/`Tap`） |
| `FPS` | 30 | 所有关键帧时间被 snap 到 1/30 秒 |
| `MIN_DURATION`/`MAX_DURATION` | 0.5 / 8.0 | 时长区间 |
| `MIN_FADE`/`MAX_FADE` | 0.2 / 0.5 | 淡入淡出区间 |
| `MAX_CURVES` | 24 | 单动作最大曲线数 |
| `MAX_KEYFRAMES_PER_CURVE` | 24 | 单曲线最大关键帧 |
| `MAX_TOTAL_KEYFRAMES` | 256 | 全动作总关键帧上限 |
| `MAX_AUTHORED_MOTIONS` | 24 | 单模型最多 24 个 AI 动作 |

**触发条件**：
1. **聊天驱动**：`emotion` 枚举共 8 个：`neutral/happy/wink/nod/thinking/surprised/shy/shakehead`。浏览器 `app.js` 的 `EMOTION_ALIASES` 把动作文件名/显示名匹配回这 8 个 emotion。
2. **动作工坊**：用户输入自然语言 prompt（≤1000 字符），AI 返回 spec 或 `{"status":"unsupported"}`。
3. **手动播放**：动作按钮点击、`?play=PromptSoul:0` 调试钩子。

### 4.3 内置动作清单（Hiyori 示例）

详见 [motion-defs/hiyori_pro_t11.ts](file:///h:/work/MateX/promptsoul-main/motion-defs/hiyori_pro_t11.ts)。

| motionId | 显示名 | 时长(秒) | fadeIn/Out | 主要参数 | 用途 |
|---|---|---|---|---|---|
| `hiyori_happy` | 开心 | 3.0 | 0.5/0.5 | ParamAngleY/Z、BodyAngleY/Z、EyeLSmile/RSmile、EyeLOpen/ROpen、BrowLY/RY、Cheek、MouthForm、MouthOpenY、Shoulder、HairAhoge | 微笑+身体轻摆+脸红+嘴型变化 |
| `hiyori_wink` | 眨眼 | 2.0 | 0.5/0.5 | ParamEyeROpen/RSmile、BrowRY、AngleX/Z、BodyAngleZ、MouthForm、MouthOpenY | 右眼眨眼+头微侧 |
| `hiyori_nod` | 点头 | 2.2 | 0.4/0.5 | ParamAngleY（±22）、BodyAngleY、EyeLOpen/ROpen、BrowLY/RY、MouthForm | 上下点头 |
| `hiyori_thinking` | 思考 | 4.0 | 0.5/0.5 | AngleX/Y/Z、EyeBallX/Y、EyeLOpen/ROpen、BrowLY/RY/LForm/RForm/LAngle/RAngle、MouthForm、BodyAngleZ | 眼球偏转+皱眉+嘴抿 |
| `hiyori_surprised` | 惊讶 | 2.5 | 0.2/0.5 | EyeLOpen/ROpen（1.2）、BrowLY/RY（1）、MouthForm（-1.5 "o"型）、AngleY、BodyAngleY、Shoulder、HairAhoge | 眼睁大+眉抬高+张嘴+后仰 |
| `hiyori_shy` | 害羞 | 4.0 | 0.5/0.5 | Cheek、AngleX/Y/Z、EyeBallX/Y、EyeLSmile/RSmile、BrowLForm/RForm、MouthForm、BodyAngleZ、Shoulder | 脸红+低头+侧脸+微笑 |
| `hiyori_shakehead` | 摇头 | 2.4 | 0.4/0.5 | ParamAngleX（-24→20→-16→10）、BodyAngleX、EyeLOpen/ROpen、BrowLForm/RForm、MouthForm | 三次左右摇头 |

**动作组合机制**：每个 motion 由 7-16 条独立曲线并行驱动，每条曲线独立设置关键帧。Hiyori 特有的"彩蛋"在 [AGENTS.md](file:///h:/work/MateX/promptsoul-main/AGENTS.md) 有记录：微笑眼需 `EyeOpen=0 + EyeSmile=1`、`MouthForm` 静止值是 1（不是 0）、Yaw 需 ±20 才显眼、Idle 时手臂停在 `ArmLA/RA=-10`。

### 4.4 动作如何驱动 Live2D 模型

**参数映射流程**（关键代码 [motion-authoring.ts](file:///h:/work/MateX/promptsoul-main/lib/server/motion-authoring.ts) `compileSpec`）：

1. `loadModelProfile` 扫描 `.model3.json`、`.cdi3.json`、`.physics3.json`、所有 `.motion3.json`，构建 `ModelProfile`：
   - `controls`：把可安全驱动的参数编号为 `c01/c02/…`（按字母序），记录 `parameterId / displayName / minimum / maximum / base`。
   - `physicsOutputs`：物理输出参数（**严禁直接驱动**）。
   - `partOpacityIds`：不透明度参数（**严禁驱动**）。
   - `safeRanges`：从已有动作观察到的 `[min, max]`。
   - `basePose`：每个参数出现频次最高的"起始值"（多数动作的开头值）。

2. AI 收到的 catalog 是脱敏的：`{control:"c01", name:"左眼开合"}`，**完全不知道真实参数 ID**。

3. AI 返回的归一化 `value∈[-1,1]` 被编译回真实范围：
   ```ts
   value = normalized >= 0
     ? control.base + normalized * (control.maximum - control.base)
     : control.base + -normalized * (control.minimum - control.base);
   ```

4. 编译后所有曲线必须满足（`validateCompiledSpec`）：
   - 起止点都等于 `base`（保证动作结束后回到基础姿势）。
   - 所有值落在 `safeRanges` 内（容差 1e-6）。
   - 时间严格递增且 snap 到 30fps。
   - 中间必须有非零值（禁止 no-op 曲线）。

5. `motionDocument` 生成符合 Cubism 4 格式的 `.motion3.json`，通过 `atomicWrite`（先写 `.<name>.<pid>.<rand>.tmp` 再 `rename`）落盘到 `models/<name>/motion/promptsoul_ai_<hash>.motion3.json`，再原子更新 `model3.json` 的 `FileReferences.Motions.PromptSoul[]` 数组。

6. 浏览器收到生成成功响应后，`reloadLive2DForGeneratedMotion`（[app.js](file:///h:/work/MateX/promptsoul-main/assets/app.js)）销毁 PIXI Application 并重新 `Live2DModel.from()`，新动作即出现在按钮列表并自动播放。

---

## 5. Live2D 渲染详解

### 5.1 渲染引擎

**核心是 PixiJS v6.5.10 + pixi-live2d-display v0.4.0 + Live2D Cubism Core**。三者全部通过 CDN 加载，**带 SRI 校验和**（[legacy-runtime.tsx](file:///h:/work/MateX/promptsoul-main/components/legacy-runtime.tsx)）：

```ts
{ source: "https://cubism.live2d.com/sdk-web/cubismcore/live2dcubismcore.min.js",
  integrity: "sha384-MeKqhuhBpq1ZqqshjOzqDOQJ/00BuDVdnNeYgPKul9hmgROzmT17WkmUeFJ9Jlrb" },
{ source: "https://cdn.jsdelivr.net/npm/pixi.js@6.5.10/dist/browser/pixi.min.js",
  integrity: "sha384-98eYPI3XO3wKMBW5IUYk3WpffOsMLc+0WSK+ZMutD8S5R6e4E7hKIqFKcdHBLOMB" },
{ source: "https://cdn.jsdelivr.net/npm/pixi-live2d-display@0.4.0/dist/cubism4.min.js",
  integrity: "sha384-x73Ez+8Lf2UpkuWDPMvQ/T8scXzifx3geDffp4EdBI2/r/z+NlTxlHA5xySHOP7n" }
```

**为何锁 PixiJS v6**（[next.config.ts](file:///h:/work/MateX/promptsoul-main/next.config.ts) 注释明确说明）：PixiJS 6 在运行时编译 WebGL uniform 同步函数，因此需要 CSP `unsafe-eval`；这是 SRI 之外对 CDN 篡改的主要防线。CSP 还额外允许 `https://cubism.live2d.com https://cdn.jsdelivr.net` 两个 script-src。

### 5.2 模型加载流程

**入口**：[legacy-runtime.tsx](file:///h:/work/MateX/promptsoul-main/components/legacy-runtime.tsx) 的 `LegacyRuntime` 组件在 `useEffect` 中：
1. 串行 `await loadScript` 三个 SDK（带 SRI、`crossOrigin: "anonymous"`、`referrerPolicy: "no-referrer"`）。
2. 全部加载成功后 `await import("@/assets/app-runtime")`，触发 `assets/app.js` 的 IIFE 执行。
3. `app.js` 的 `init()` 依次：`loadNpcConfig → applyNpcConfig → initChat → initMotionWorkshop → initLive2D`。

**模型解析**（[app.js](file:///h:/work/MateX/promptsoul-main/assets/app.js) `resolveModelJson`）：
1. 优先读 URL 参数 `?model=<path>`（调试用）。
2. 否则 `fetch("model.config.json")` 拿到 `{model3: "models/hiyori_pro_t11/hiyori_pro_t11.model3.json"}`。
3. 在 URL 上加 `?_promptsoul_motion=<revision>` 查询参数，**这是为了让 pixi-live2d-display 在生成新动作后强制刷新缓存**。

**PIXI Application 创建**：
```js
const app = new window.PIXI.Application({
  backgroundAlpha: 0,
  preserveDrawingBuffer: true,   // 用于截图验证
  resizeTo: dom.stage,
  autoDensity: true,
  resolution: window.devicePixelRatio || 1,
  antialias: true,
});
const model = await window.PIXI.live2d.Live2DModel.from(modelJson);
app.stage.addChild(model);
```

### 5.3 核心 API

| 操作 | API | 说明 |
|---|---|---|
| 加载模型 | `PIXI.live2d.Live2DModel.from(modelJsonUrl)` | 异步返回 model 实例 |
| 播放动作 | `model.motion(group, index, PIXI.live2d.MotionPriority.FORCE)` | group 如 `PromptSoul`/`Idle`，index 是动作在组内的序号 |
| 监听动作结束 | `model.internalModel.motionManager.on("motionFinish", cb)` | 动作播放完成回调 |
| 读取动作组 | `model.internalModel.settings.motions` | 返回 `{PromptSoul:[...], Idle:[...]}` |
| 销毁 | `pixiApp.destroy(true, {children:true, texture:false, baseTexture:false})` | 释放 WebGL 资源 |
| 缩放 | `model.scale.set(s)` + `model.position.set(x,y)` | 缩放与定位 |
| 锚点 | `model.anchor.set(0.5, 0.5)` | 居中锚点 |
| 拖拽 | `model.on("pointerdown"/"pointermove"/"pointerup")` + `model.interactive=true` | 鼠标拖拽 |
| 滚轮缩放 | `app.view.addEventListener("wheel")` + `zoomAt(x,y,scale)` | 鼠标滚轮缩放 |
| 双指捏合 | `pointerdown/move` + `touches.size===2` + 距离比 | 触摸屏双指缩放 |

### 5.4 表情切换机制

**没有独立的 Expression API**——所有表情都是**通过 motion 曲线驱动 ParamEyeLOpen/ParamEyeLSmile/ParamMouthForm 等参数**实现的。`hiyori_happy` 同时驱动 16 条曲线（包含 `EyeLSmile=1 + EyeLOpen=0` 的"微笑眼"组合）就是表情。`emotion→motion` 映射在 `app.js` `buildMotionDeck`：扫描 `PromptSoul` 组所有动作，用 `detectMotionEmotion`（按文件名/显示名匹配 `EMOTION_ALIASES`）建立 `emotionMotions: Map<emotion, {group,index,label,button}>`，聊天收到 emotion 后调 `playEmotion`。

---

## 6. 大模型 Provider 适配详解

### 6.1 Provider 抽象层设计

**三层架构**（全部自研，无任何 SDK 依赖）：

```
provider-store.ts     ← 配置存储（环境变量 + 进程内存覆盖）
   ↑
provider-request.ts   ← HTTP 边界保护（loopback + 同源 + JSON 体积限制）
   ↑
provider-client.ts    ← OpenAI 兼容 Chat Completions 客户端（fetch + abort）
   ↑
chat-service.ts / motion-api.ts   ← 业务消费方
```

**provider-store.ts 关键设计**：
- `ProviderSettingsSnapshot` 用 `#apiKey` 私有字段 + `Object.freeze`，**即使被序列化也只暴露 `toPublicSettings()` 的脱敏视图**（`mode/source/model/apiBase/hasApiKey`，**没有 key**）。
- `toJSON()` 与 `[NODE_INSPECT]()` 都返回脱敏视图，**Node Inspector 也看不到 key**。
- 进程内存存储用 `Symbol.for("promptsoul.provider.runtime.v1")` 挂在 `globalThis` 上，**HMR/开发模式重载不丢失**。
- 单次赋值是 commit point：并发请求要么看到旧快照要么看到完整新快照，**永不出现半更新状态**。
- 配置优先级：UI 临时配置 > 环境变量（`NPC_API_KEY` → `OPENAI_API_KEY`，`NPC_API_BASE`，`NPC_MODEL`）。

**provider-request.ts 关键设计** `assertLocalSameOriginMutation`：
- 改配置必须满足三重校验：①hostname 是 loopback（`localhost/127.x/::1`）；②`Host` 头与请求 URL 的 port 一致；③`Origin` 头等于 Host 头的 origin 且 `sec-fetch-site: same-origin`。
- 读 body 有 16KB 上限，必须 `application/json`，禁止 `content-encoding`。
- 仅 GET（读配置）允许任意来源，POST/DELETE 必须本机同源。

**provider-client.ts 关键设计** `performRequest`：
- `normalizeChatCompletionsUrl`：把 `apiBase` 规范化为 `.../chat/completions`，**自动补全路径**。
- 请求体：`{model, messages, stream:false}`，**强制非流式**。
- 请求头：`Authorization: Bearer <key>`、`User-Agent: promptsoul-local/2.0`、`Accept: application/json`、`Content-Type: application/json`。
- 请求体上限 128KB，响应体上限 512KB。
- 超时 30 秒（chat）/ 90 秒（motion）。
- 错误码映射：401/403→`provider_auth_error`，408/504→`provider_timeout`，其余→`provider_error`。
- **强制 `redirect: "error"`**：禁止跟随重定向，防 SSRF。

### 6.2 `.env.example` 配置项

```bash
NPC_API_BASE=https://api.openai.com/v1
NPC_MODEL=gpt-5.6-luna
# NPC_API_KEY 必须在 shell 中 export 或在 UI 临时填写
```

| 变量 | 默认值 | 说明 |
|---|---|---|
| `NPC_API_KEY` | 无（回落到 `OPENAI_API_KEY`） | 首选服务端 Key |
| `OPENAI_API_KEY` | 无 | 兼容现有 OpenAI 配置 |
| `NPC_API_BASE` | `https://api.openai.com/v1` | OpenAI 兼容 API 根 |
| `NPC_MODEL` | `gpt-5.6-luna` | 模型名 |

### 6.3 OpenAI 耦合点与 DeepSeek 适配方案

**OpenAI 耦合点清单**（按强到弱）：

| 耦合点 | 位置 | 强度 | 说明 |
|---|---|---|---|
| URL 路径 `/chat/completions` | provider-client.ts | **弱** | `normalizeChatCompletionsUrl` 自动补全，DeepSeek 也是 `/v1/chat/completions`，**零改动** |
| `Authorization: Bearer` | provider-client.ts | **弱** | DeepSeek 同样支持 |
| 请求体 `{model, messages, stream:false}` | provider-client.ts | **弱** | OpenAI 标准格式，DeepSeek 完全兼容 |
| 响应解析 `choices[0].message.content` | provider-client.ts | **弱** | DeepSeek 响应结构完全一致 |
| 默认 `apiBase` | provider-store.ts | **弱** | 仅是默认值，UI/env 可覆盖 |
| 默认 `model='gpt-5.6-luna'` | provider-store.ts | **中** | 字面字符串，但 UI/env 可覆盖 |
| System prompt 强制 JSON | chat-service.ts | **中** | 要求 AI 返回 `{"reply","emotion"}` 紧凑 JSON，**DeepSeek V3.x/V4 均能遵循** |
| Motion system prompt | motion-authoring.ts | **中** | 要求 AI 严格按 schema 返回 spec 或 `{"status":"unsupported"}`，**对模型指令遵循能力要求较高** |

**DeepSeek V3.x/V4 适配方案（最小改动）**：

**方案一：零代码改动**（推荐先试）—— 在 UI 设置面板或环境变量中配置：
```bash
export NPC_API_KEY="<你的 DeepSeek key>"
export NPC_API_BASE="https://api.deepseek.com/v1"
export NPC_MODEL="deepseek-chat"   # 或 deepseek-reasoner
```
DeepSeek API 完全 OpenAI 兼容，`/v1/chat/completions` 路径、`Bearer` 鉴权、`choices[0].message.content` 响应结构全部一致，**直接可用**。

**方案二：让 DeepSeek 成为内置默认**（可选）—— 修改 [provider-store.ts](file:///h:/work/MateX/promptsoul-main/lib/server/provider-store.ts)：
```ts
const DEFAULT_API_BASE = "https://api.deepseek.com/v1";
export const DEFAULT_MODEL = "deepseek-chat";
```
同步更新 `.env.example`、[provider-settings.tsx](file:///h:/work/MateX/promptsoul-main/components/provider-settings.tsx) 的 `FALLBACK_SETTINGS`、README 表格。

**方案三：多 Provider 路由**（功能扩展，非必须）—— 项目当前架构是"单 active provider"。若要做"按任务路由到不同 provider"（例如 chat 走 DeepSeek、motion 生成走 OpenAI），需扩展 `provider-store.ts` 为 `Map<task, ProviderSettings>`，修改 `chat-service.ts` 和 `motion-api.ts` 的 `getProviderSettings()` 调用。

**DeepSeek Reasoner（R1/V4 推理模型）特殊处理**：如果使用 `deepseek-reasoner`，其响应会在 `message.content` 之外多一个 `reasoning_content` 字段。当前 `extractProviderContent` 只取 `message.content`，**会丢弃 reasoning 内容**——这通常是我们想要的（只要最终答案），但 reasoner 的 latency 更高，可能需要把 `MOTION_PROVIDER_TIMEOUT_MS` 从 90 秒提到 180 秒。

**结论**：DeepSeek V3.x/V4 的适配**几乎是零代码**，主要是配置层面的工作。

---

## 7. API 端点清单

| 方法 | 路径 | 鉴权 | 功能 | 返回 |
|---|---|---|---|---|
| POST | `/api/chat` | 同源 JSON | 聊天，返回角色回复+emotion | `{reply, emotion, mode}` |
| GET | `/api/provider` | 任意 | 读取脱敏 Provider 配置 | `{mode, source, model, apiBase, hasApiKey}` |
| POST | `/api/provider` | **本机同源** | 设置临时 Provider 配置（进程内存） | 同上 |
| DELETE | `/api/provider` | **本机同源** | 清除临时 Key，回落环境变量 | 同上 |
| GET | `/api/status` | 任意 | 轻量状态探针 | `{mode, model, persona}` |
| GET | `/api/motions/capabilities` | 任意 | 查询动作工坊能力+已生成动作列表 | `{available, mode, group, maxPromptLength, motions[]}` |
| POST | `/api/motions/generate` | **本机同源** | 用 prompt 生成新动作 | `{motion, message, modelRevision}` |
| DELETE | `/api/motions/[motionId]` | **本机同源** | 删除指定 AI 动作 | `{motion, message, modelRevision, cleanupPending}` |
| GET | `/npc.config.json` | 任意 | 静态文件（Next public 映射） | 角色/UI 配置 |
| GET | `/model.config.json` | 任意 | 静态文件（Git 忽略） | `{name, model3}` 当前模型指针 |
| GET | `/models/<path>` | 任意 | 静态文件（模型工作副本） | `.model3.json`/`.moc3`/纹理等 |

**所有动态路由统一约定**：`runtime="nodejs"`、`dynamic="force-dynamic"`、`Cache-Control: no-store`、`X-Content-Type-Options: nosniff`。错误响应统一格式 `{error: {code, message}}`。

---

## 8. 可复用性评估

| 模块 | 路径 | 可复用度 | 说明 |
|---|---|---|---|
| **Live2D 渲染运行时** | `assets/app.js` + `app-runtime.ts` + `legacy-runtime.tsx` | ★★★★☆ | 单 IIFE，无依赖，可直接拷贝。**唯一改造点**：把 `fetch("/api/...")` 改成你的后端地址，把 `fetch("model.config.json")` 改成你的模型服务接口。SDK 加载逻辑（SRI+CSP）可直接复用。 |
| **样式** | `assets/styles.css` | ★★★★☆ | 暗色主题、响应式、中日韩字体栈，可直接复用或作为设计基线。 |
| **模型导入管线** | `lib/server/model-{files,zip,setup,analysis}.ts` | ★★★★★ | **整套可直接复用**。自研 ZIP 解压器（无 yauzl 依赖）带 CRC32 校验、路径穿越防御、ZIP64 拒绝、符号链接拒绝，**安全性极高**。`setupModel` 接受 ZIP 或目录，输出 `models/<name>/` + `model.config.json`。 |
| **Hiyori 下载器** | `lib/server/model-demo.ts` | ★★☆☆☆ | 与 Live2D 官方下载地址强绑定，**仅 Hiyori 用**。换模型时整体替换。 |
| **动作定义编译器** | `lib/server/motion-generator.ts` + `motion-defs/<model>.ts` | ★★★★★ | **可直接复用**。`buildCurve/buildMotion` 是纯函数，`define(curve, motion)` DSL 简洁。新模型只需写新的 `motion-defs/<model>.ts`。 |
| **动作验证器** | `lib/server/motion-validator.ts` | ★★★★★ | **可直接复用**。独立校验 `.motion3.json` 是否符合安全约束。 |
| **AI 动作生成器** | `lib/server/motion-{api,authoring}.ts` | ★★★★☆ | 核心安全层设计精良（脱敏 catalog + 严格 JSON 扫描器 + 编译时校验 + 原子写 + 跨进程锁）。**改造点**：`loadModelProfile` 硬编码了 `models/` 目录结构，换存储方案需调整路径解析。`withExclusiveLock` 用 `mkdir` 模拟 flock，**Windows 兼容**。 |
| **Provider 抽象层** | `lib/server/provider-{store,request,client}.ts` | ★★★★★ | **可直接复用**。零依赖、loopback 校验、进程内存 Key、脱敏快照、超时/体积限制，**安全设计周到**。适配任何 OpenAI 兼容服务零代码。 |
| **聊天服务** | `lib/server/chat-service.ts` | ★★★☆☆ | `demoReply`（确定性兜底）+ `parseModelResponse`（容错 JSON 解析）可复用。但 `loadPersona` 与 `npc.config.json` 路径耦合，需调整。System prompt 强制 JSON 输出，**对 DeepSeek 等指令遵循能力强的模型效果好**。 |
| **页面骨架** | `app/page.tsx` + `app/layout.tsx` | ★★☆☆☆ | 是 PromptSoul 品牌定制的"实验室"风格 UI。**结构性骨架可参考**（角色舞台+聊天+动作工坊三栏布局），但视觉细节需重设计。 |
| **Provider 设置 UI** | `components/provider-settings.tsx` | ★★★★☆ | 通用 OpenAI 兼容设置面板，**可直接复用**。dialog + 表单 + 脱敏显示 + 清除临时 Key，安全提示完善。 |
| **npc.config.json** | `npc.config.json` | ★★★★☆ | 配置结构清晰（brand/npc/suggestions/demoReplies），可直接复用。 |
| **CI/测试基建** | `.github/workflows/ci.yml` + `tests-node/*.test.ts` | ★★★★☆ | `node:test` 内置测试框架，零依赖。测试模式可直接复用。 |
| **`verify:browser` 脚本** | `tools/verify_browser.sh` | ★★☆☆☆ | 依赖 Bash + curl + Chrome，**Windows 原生不支持，需 WSL**。可考虑用 Playwright 重写。 |

---

## 9. 嵌入 Mate8 桌宠的可行性分析

### 9.1 技术匹配度

| 维度 | PromptSoul 现状 | Mate8 桌宠预期 | 匹配度 |
|---|---|---|---|
| **运行时** | Node 22+ Next.js 单体 | Tauri 桌面应用 | **中**。Next 单体需改造为嵌入式服务或拆出 `lib/server/*` 作为独立 Node 模块；Tauri 后端是 Rust，需要桥接。 |
| **Live2D 渲染** | PixiJS v6 + pixi-live2d-display + Cubism Core（浏览器端） | Tauri WebView 渲染 | **高**。渲染层是浏览器技术栈，Tauri webview 直接可用。 |
| **模型加载** | 从 `models/` 目录读 `.model3.json` + ZIP 导入 | 桌面端本地资源管理 | **高**。模型文件可作为 Tauri resource 打包。 |
| **聊天/动作生成** | OpenAI 兼容 API（DeepSeek 零代码适配） | 接入大模型 | **高**。Provider 抽象层设计良好，DeepSeek/OpenAI/本地模型均可。 |
| **动作系统** | 7 个内置动作 + AI 动作工坊 | 桌宠需要更丰富的日常动作 | **中**。动作 DSL 可扩展，但内置动作偏少，需补充"待机/呼吸/眨眼/走动"等循环动作。 |
| **安全沙箱** | loopback+同源+本机文件 | 桌面应用天然本机 | **高**。安全约束在桌面环境下自然满足。 |
| **存储** | 文件系统（models/、motion-defs/generated/） | 桌面应用本地存储 | **高**。可直接用 Tauri `appConfigDir` 替代 `process.cwd()`。 |
| **UI** | Web 响应式三栏布局 | 桌宠悬浮窗+设置面板分离式 | **中**。需要从"网页三栏布局"改造为"桌宠悬浮窗+设置面板"分离式 UI。 |

### 9.2 改造工作量估算

| 改造项 | 工作量 | 说明 |
|---|---|---|
| **拆分 Next.js** | 中（3-5 人天） | 把 `lib/server/*` 抽离为独立 Node 模块或 Tauri sidecar 进程；`app/api/*` 改造为 IPC 或本地 HTTP server。 |
| **Live2D 渲染嵌入** | 低（1-2 人天） | Tauri webview 直接复用 `legacy-runtime.tsx` + `app.js`，需放开 CSP `unsafe-eval`。 |
| **Provider 适配 DeepSeek** | 极低（0.5 人天） | 改 env 或 UI 配置即可。 |
| **动作 DSL 扩展** | 中（5-10 人天） | 为桌宠场景补充"待机呼吸""鼠标跟随""睡眠"等循环动作。**注意**：当前 `MIN_DURATION=0.5`、`MAX_DURATION=8`、`Loop=false`，循环动作需放开这些约束或用 `Idle` 组而非 `PromptSoul` 组。 |
| **桌宠 UI 重构** | 高（10-15 人天） | 悬浮窗、托盘、设置面板、聊天气泡、动作触发器。可复用 `provider-settings.tsx`，但 `page.tsx` 整体重写。 |
| **模型管理 UI** | 中（3-5 人天） | 桌宠需可视化模型切换器，复用 `setup:model`/`analyze:model` 脚本逻辑。 |
| **测试与验证** | 中（3-5 人天） | 复用 `tests-node/*.test.ts` 模式，补充桌宠场景测试。 |
| **总计** | **约 25-45 人天** | 取决于架构选择（Tauri sidecar vs 纯 Rust 重写）。 |

### 9.3 风险点

1. **PixiJS v6 锁定风险**：v6 已不是最新（v8 已发布），但 pixi-live2d-display 0.4.0 仅兼容 v6。升级到 PixiJS v8 需要等待 pixi-live2d-display 新版本或换用其他 Live2D 绑定库。**桌面应用若锁 v6，长期维护存在风险**。

2. **CSP `unsafe-eval` 风险**：PixiJS v6 运行时编译 WebGL uniform 同步函数需要 `unsafe-eval`。Tauri 默认 CSP 较严，需在 `tauri.conf.json` 中显式放开。**这会降低渲染层安全性**，建议离线托管 SDK 并加强 SRI 校验。

3. **Live2D 许可证风险**（**最大风险**）：Hiyori 模型仅供演示，**商用必须替换为自有授权模型**。Live2D Cubism Core 是**专有许可**，商用需购买 Live2D 商用授权。PixiJS/pixi-live2d-display 是 MIT，相对宽松。**桌宠商用前必须完成许可证审计**。

4. **动作生成的 AI 成本**：每次动作生成会向 provider 发送 catalog（约 1-2KB）+ prompt，响应是结构化 JSON（约 2-4KB）。**DeepSeek V3.x/V4 单次成本约 ¥0.01-0.05**，可接受。但 `MOTION_PROVIDER_TIMEOUT_MS=90s` 在 reasoner 模型下可能不够。

5. **进程内存 Key 的桌面友好性**：当前设计是"服务重启即清除 Key"。桌宠场景下用户期望"配置一次长期生效"，**需要改造为持久化到系统钥匙串**（Windows Credential Manager）。这是**安全边界的实质性放宽**，需谨慎设计。

6. **Windows 路径兼容性**：项目大量使用 `path.relative`/`path.resolve`，`motion-authoring.ts` 显式拒绝包含 `\` 的相对路径——这是为防穿越。**Windows 原生路径分隔符是 `\`，但项目用 `/` 拼接**，需确保所有入口都规范化。当前测试套件跑在 Node 22，Windows 兼容性应该已验证。

7. **`tools/verify_browser.sh` 的 Windows 原生不支持**：CI 依赖 Bash + curl + Chrome，**Windows 需 WSL**。如果 Mate8 团队用 Windows CI，需用 Playwright 重写。

8. **Tauri 集成的架构选择**：PromptSoul 是 Node.js 服务端 + 浏览器渲染。嵌入 Tauri 有两条路：
   - **方案 A（Tauri Sidecar）**：把 Node 服务作为 Tauri sidecar 进程启动，前端 webview 直连本地 Node HTTP。**改造最小，但引入 Node 运行时依赖**（打包体积 +50MB+）。
   - **方案 B（Rust 重写后端）**：把 `lib/server/*` 用 Rust 重写，通过 Tauri command 暴露给前端。**改造最大，但最纯粹**，无 Node 依赖。
   - **方案 C（前端纯静态 + Tauri command）**：保留 `assets/app.js` 的渲染层，把 `lib/server/*` 的逻辑（chat/motion/provider）用 Rust 重写为 Tauri command。**折中方案**。

### 9.4 推荐改造路径

**阶段一（MVP，2 周）**：
- 架构选择：**方案 A（Tauri Sidecar）**，最大化复用现有 Node 代码。
- 把 PromptSoul 的 `lib/server/*` + `app/api/*` 作为 sidecar 启动。
- Tauri webview 加载 `assets/app.js` + `legacy-runtime.tsx`。
- 接入 DeepSeek（改 env 即可）。
- 跑通"聊天→emotion→动作"闭环。
- **交付物**：桌宠能聊天、能做 7 个内置动作。

**阶段二（动作丰富化，2 周）**：
- 为桌宠场景补充 10-15 个循环动作（待机/呼吸/眨眼/转头/鼠标跟随响应）。
- 可能需要放宽 `Loop=false` 约束或新建 `IdleMate8` 动作组。
- 把常用动作提炼成 HostAPI 接口，让 Mate8 主程序可以通过 `host.request_motion(plugin_id, motion_name)` 触发桌宠动作。
- **交付物**：桌宠有丰富的日常动作，可被主程序事件驱动。

**阶段三（桌面化，2 周）**：
- 悬浮窗（无边框、置顶、点击穿透、拖拽移动）。
- 托盘菜单（显示/隐藏、设置、退出）。
- 系统钥匙串持久化 Key（Windows Credential Manager）。
- 模型切换 UI。
- 设置面板（复用 `provider-settings.tsx`）。
- **交付物**：完整的桌宠桌面应用体验。

**阶段四（商用化，2-4 周）**：
- 替换 Hiyori 为授权模型（**这是上线商店的前置条件**）。
- CSP 离线托管 SDK（不再依赖 CDN）。
- Playwright 替代 `verify:browser`。
- 性能优化与打包（减小体积）。
- **交付物**：可上商店的商用版本。

---

## 10. 关于"提炼常用动作供 HostAPI 调用"的方案

用户需求：**把常用动作都提炼下来，让 Mate8 插件可以利用 hostapi 给 promptsoul 发送动作请求，soul 可以直接动起来。**

### 10.1 动作清单建议

基于 PromptSoul 现有 7 个动作 + 桌宠场景补充，建议提炼以下动作集：

| 动作名 | emotion | 用途 | 触发场景 |
|---|---|---|---|
| `idle` | neutral | 待机呼吸（循环） | 默认状态 |
| `happy` | happy | 开心 | 任务完成、用户表扬 |
| `wink` | wink | 眨眼 | 闲适互动 |
| `nod` | nod | 点头 | 确认操作、用户正确输入 |
| `thinking` | thinking | 思考 | 加载中、AI 推理中 |
| `surprised` | surprised | 惊讶 | 异常、错误 |
| `shy` | shy | 害羞 | 用户夸奖 |
| `shakehead` | shakehead | 摇头 | 操作失败、拒绝 |
| `wave` | — | 招手 | 启动、欢迎 |
| `sleep` | — | 睡眠（循环） | 长时间无操作 |
| `wake` | — | 醒来 | 从睡眠恢复 |
| `look_around` | — | 环顾 | 鼠标长时间不动 |

### 10.2 HostAPI 设计建议

在 Mate8 的 ABI 中扩展一个桌宠动作接口：

```rust
// monitor_plugin_abi 扩展
pub struct HostApiV3 {
    // ... 现有字段 ...
    /// 请求桌宠播放指定动作
    /// motion_name: 动作名（如 "happy"、"nod"）
    /// 返回：0=成功，非 0=失败码
    pub request_pet_motion: Option<extern "C" fn(motion_name: *const c_char) -> i32>,
}
```

插件调用：
```rust
if let Some(request_motion) = host.request_pet_motion {
    let c_name = CString::new("happy").unwrap();
    request_motion(c_name.as_ptr());
}
```

### 10.3 实现路径

1. **桌宠进程监听动作请求**：桌宠作为独立窗口（或 Tauri sidecar），监听来自主程序的动作请求。
2. **主程序转发**：Mate8 主程序收到插件的 `request_pet_motion` 调用后，通过 IPC（Tauri event 或本地 HTTP）转发给桌宠进程。
3. **桌宠执行动作**：桌宠收到请求后，调用 `model.motion("PromptSoul", index, FORCE)` 播放对应动作。
4. **动作映射表**：桌宠维护一个 `motion_name → {group, index}` 的映射表，支持内置动作和 AI 生成动作。

---

## 11. 核心结论

1. **技术栈匹配度**：PromptSoul 的 Live2D 渲染层、模型导入管线、动作 DSL、Provider 抽象层**可直接复用**，与 Mate8 的 Tauri 架构匹配度高。

2. **DeepSeek 适配**：**几乎是零代码**，主要是配置层面的工作（改 env 或 UI 配置）。DeepSeek V3.x/V4 完全 OpenAI 兼容。

3. **嵌入 Mate8 桌宠**：**技术可行**，主要工作集中在 UI 重构和动作丰富化。推荐用 Tauri Sidecar 方案（方案 A）最大化复用现有代码，总工作量约 25-45 人天。

4. **最大风险**：**Live2D 商用许可证**。Hiyori 模型仅供演示，Cubism Core 是专有许可，商用必须购买授权并替换模型。这是上线商店的前置条件。

5. **动作提炼**：建议提炼 12 个常用动作（8 个 emotion + 4 个桌宠专属），通过扩展 HostAPI 让 Mate8 插件可以驱动桌宠动作。

6. **自研 vs 三方比例**：PromptSoul 自研代码约 6500+ 行（约 70%），三方依赖 30%（以 CDN 形式引入）。自研部分质量较高，安全设计周到，可复用价值大。

---

*报告完毕。如需进一步深入某个模块的代码细节，或需要具体的改造实施方案，可继续探讨。*
