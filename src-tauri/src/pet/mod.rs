// =====================================================================
//  pet/mod.rs
//  ---------------------------------------------------------------------
//  桌面伴侣子系统（VRM 3D + AI 聊天）。
//
//  设计原则：
//    - 渲染层在前端（Pet.vue 用 Three.js + @pixiv/three-vrm）
//    - 业务层在 Rust（资源路径解析、动作能力查询、AI provider、聊天）
//    - 通信走 Tauri command（前端 invoke）和 Tauri event（Rust 主动推）
//
//  子模块：
//    vrm_resources: VRM 模型/动画资源路径查找 + capabilities 数据结构
//    capabilities:  VRM 动作能力查询（builtin 程序化动作 + .fbx/.vrma 文件扫描）
//    provider:      OpenAI 兼容 Chat Completions 客户端（reqwest + rustls）
//    chat:          聊天服务（demo reply + AI chat）
//    host:          request_pet_motion C 回调实现（emit Tauri event）
//
//  动作类型（与前端 vrm-pose.ts / vrm-fbx.ts / vrm-vrma.ts 对应）：
//    1. JSON 程序化关键帧（vrm-pose.ts MOTION_LIBRARY）：Rust 端只列名称，
//       前端用关键帧插值驱动 VRM humanoid 骨骼
//    2. Mixamo FBX（vrm-fbx.ts）：Rust 端提供 .fbx 文件路径，
//       前端 FBXLoader 加载 + retarget mixamorig 骨骼到 VRM humanoid
//    3. VRM Animation .vrma（vrm-vrma.ts）：Rust 端提供 .vrma 文件路径，
//       前端 GLTFLoader + VRMAnimationLoaderPlugin 自动对齐 humanoid
// =====================================================================

pub mod capabilities;
pub mod chat;
pub mod host;
pub mod provider;
pub mod vrm_resources;

use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::config::PetConfig;

/// 全局 PetConfig（由 setup 阶段注入）。
/// 插件通过 host_api::request_pet_motion 调用时读取此配置判断桌面伴侣是否就绪。
pub struct PetState {
    pub config: Mutex<PetConfig>,
}

/// 桌面伴侣事件载荷（Rust → 前端 via Tauri event）。
///
/// 事件名 `pet-motion-request`：插件请求桌面伴侣播放动作。
/// 事件名 `pet-model-changed`：模型切换，前端需重新加载 VRM。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PetMotionRequest {
    /// 动作名（emotion 别名或 motionId）
    pub motion_name: String,
    /// 持续时间（秒），<=0 表示用动作自身 duration
    pub duration: f32,
    /// 完成后恢复策略：0=恢复先前动作，1=清空回 idle
    pub restore_policy: u8,
}
