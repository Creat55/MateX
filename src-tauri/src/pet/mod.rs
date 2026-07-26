// =====================================================================
//  pet/mod.rs
//  ---------------------------------------------------------------------
//  桌面伴侣伴侣子系统（基于 PromptSoul 改造的 Live2D 桌面伴侣）。
//
//  设计原则：
//    - 渲染层在前端（Pet.vue 用 PixiJS + pixi-live2d-display）
//    - 业务层在 Rust（动作定义/编译/存储、AI provider、聊天、动作生成）
//    - 通信走 Tauri command（前端 invoke）和 Tauri event（Rust 主动推）
//    - 动作文件落盘到 appConfigDir/pet/<model>/motion/，避免重复 token 消费
//
//  子模块：
//    motion_doc:    MotionDocument 数据结构 + build_curve/build_motion 纯函数
//    motion_defs:   内置动作定义（从 motion-defs/hiyori_pro_t11.ts 移植）
//    motion_store:  动作文件落盘 + model3.json 合并 + 模型 profile
//    provider:      OpenAI 兼容 Chat Completions 客户端（reqwest + rustls）
//    chat:          聊天服务（demo reply + AI chat）
//    motion_api:    AI 动作生成（脱敏 catalog + 严格 JSON 解析 + 编译落盘）
//    host:          request_pet_motion C 回调实现（emit Tauri event）
// =====================================================================

pub mod chat;
pub mod host;
pub mod motion_api;
pub mod motion_defs;
pub mod motion_doc;
pub mod motion_store;
pub mod provider;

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
/// 事件名 `pet-model-changed`：模型切换，前端需重新加载 Live2DModel。
/// 事件名 `pet-motion-list-changed`：动作列表变化（生成/删除），前端需刷新按钮。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PetMotionRequest {
    /// 动作名（emotion 别名或 motionId）
    pub motion_name: String,
    /// 持续时间（秒），<=0 表示用动作自身 duration
    pub duration: f32,
    /// 完成后恢复策略：0=恢复先前动作，1=清空回 idle
    pub restore_policy: u8,
}
