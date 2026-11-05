// =====================================================================
//  pet/capabilities.rs
//  ---------------------------------------------------------------------
//  VRM 模型动作能力查询。
//
//  职责：
//    1. 列出当前模型的可用动作（builtin 程序化动作 + .fbx/.vrma 文件扫描）
//    2. 返回 MotionCapabilities 给前端 capabilities 接口
//
//  动作来源（与前端 vrm-pose.ts / vrm-fbx.ts / vrm-vrma.ts 对应）：
//    - 程序化动作（vrm-pose.ts MOTION_LIBRARY）：VRM_BUILTIN_MOTIONS 常量定义
//    - Mixamo FBX（vrm-fbx.ts retarget）：resources/pet/animations/<name>.fbx
//    - VRM Animation（vrm-vrma.ts）：resources/pet/animations/<name>.vrma
//
//  优先级：若 builtin 程序化动作名与 .fbx/.vrma 文件同名，标记为 clip 文件
//  （前端优先走 clip 路径，质量比程序化关键帧好）。
// =====================================================================

use crate::config::PetConfig;
use crate::pet::vrm_resources::{
    self, AuthoredMotionInfo, MotionCapabilities,
};

/// 前端聊天页输入框的 prompt 长度上限（保留字段，VRM 模式不再使用 AI 生成）
const MAX_PROMPT_LENGTH: usize = 1000;

/// 动作组名（前端 Pet.vue 监听 pet-motion-request 时使用，保留兼容字段）
const MOTION_GROUP: &str = "PromptSoul";

/// VRM 内置程序化动作清单（motion_id, name, duration, fade_in, fade_out）
///
/// motion_id 必须与前端 vrm-pose.ts 的 MOTION_LIBRARY 键名一致，
/// 这样 pet_play_motion → pet-motion-request → Pet.vue playMotion → playVrmMotion 链路才能正确匹配。
/// duration/fadeIn/fadeOut 也与 MOTION_LIBRARY 对齐，保证前端显示与实际播放一致。
/// 循环动作（dance/sit/run/shelter/shiver/sleepy）duration 标为 0.0，前端显示为 "0.0s"。
const VRM_BUILTIN_MOTIONS: &[(&str, &str, f32, f32, f32)] = &[
    ("wave", "Wave", 3.0, 0.25, 0.35),
    ("nod", "Nod", 1.6, 0.15, 0.25),
    ("shakehead", "Shake Head", 1.8, 0.15, 0.25),
    ("happy", "Happy", 2.4, 0.2, 0.35),
    ("shy", "Shy", 3.6, 0.3, 0.45),
    ("thinking", "Thinking", 3.6, 0.3, 0.4),
    ("surprised", "Surprised", 1.4, 0.08, 0.3),
    ("dance", "Dance", 0.0, 0.4, 0.5),
    ("sit", "Sit", 0.0, 0.5, 0.5),
    ("bow", "Bow", 1.9, 0.25, 0.35),
    ("wipe_sweat", "Wipe Sweat", 3.6, 0.2, 0.35),
    ("yawn", "Yawn", 3.8, 0.3, 0.45),
    ("run", "Run", 0.0, 0.3, 0.3),
    ("shelter", "Shelter", 0.0, 0.4, 0.4),
    ("idea", "Idea", 2.2, 0.12, 0.3),
    ("angry", "Angry", 2.2, 0.15, 0.3),
    ("sleepy", "Sleepy", 0.0, 0.5, 0.5),
    ("cheer", "Cheer", 2.0, 0.15, 0.3),
    ("clap", "Clap", 2.6, 0.2, 0.3),
    ("shiver", "Shiver", 0.0, 0.4, 0.4),
    ("stretch", "Stretch", 2.6, 0.3, 0.4),
    ("peek", "Peek", 2.8, 0.25, 0.35),
    ("jump", "Jump", 1.4, 0.12, 0.3),
];

/// 为未在预定义列表中的动画文件生成友好显示名。
///
/// 规则：
///   - "vrma_01" ~ "vrma_99" → "VRMA 01" ~ "VRMA 99"（Booth 下载的 VRM Animation 默认名）
///   - 其他：首字母大写（"angry" → "Angry"）
///
/// 不使用 i18n：这些都是文件名衍生的标识符，前端展示时可再做本地化。
fn friendly_animation_name(stem_lower: &str) -> String {
    // vrma_NN 模式：去掉下划线，VRMA 全大写，NN 保留
    if let Some(suffix) = stem_lower.strip_prefix("vrma_") {
        if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
            return format!("VRMA {}", suffix);
        }
    }
    // 兜底：首字母大写
    match stem_lower.chars().next() {
        Some(first) => {
            let rest: String = stem_lower.chars().skip(1).collect();
            format!("{}{}", first.to_uppercase(), rest)
        }
        None => stem_lower.to_string(),
    }
}

/// 列出当前模型的动作能力（builtin 程序化动作 + .fbx/.vrma 文件扫描）。
///
/// VRM 模型动作来源优先级：
///   1. Mixamo clip 动画（resources/pet/animations/<name>.fbx）—— 若存在则优先使用，
///      file 字段标为 "<name>.fbx"，前端据此走 playVrmClipMotion 路径
///   2. VRM Animation（resources/pet/animations/<name>.vrma）—— 同上但扩展名为 .vrma
///   3. 程序化动作（vrm-pose.ts MOTION_LIBRARY）—— 无对应文件时回退使用，
///      file 字段标为 "<name>.vrm-motion"，前端走 playVrmMotion 路径
///
/// authored_motions 字段恒为空（VRM 模型不再支持 AI 生成动作，保留字段仅供前端类型兼容）。
pub fn list_capabilities(
    app: &tauri::AppHandle,
    config: &PetConfig,
    _model_name: &str,
) -> Result<MotionCapabilities, std::io::Error> {
    let mode = if config.ai.api_key.trim().is_empty() {
        "demo"
    } else {
        "provider"
    };

    // 扫描 resources/pet/animations/ 下已有的 .fbx/.vrma 动画（小写名 + 扩展名）
    let available_clips = vrm_resources::list_available_animations_with_ext(app);

    // 1. 先加入 23 个程序化预定义动作（若有同名 .fbx/.vrma 则标记为 clip）
    let mut builtin_motions: Vec<AuthoredMotionInfo> = VRM_BUILTIN_MOTIONS
        .iter()
        .map(|(id, name, dur, fin, fout)| {
            // 查找匹配的扩展名：预定义动作优先匹配 .fbx（Mixamo），回退 .vrma
            let ext = available_clips
                .iter()
                .find(|(stem, _)| stem == id)
                .map(|(_, ext)| ext.as_str());
            let file = match ext {
                Some(e) => format!("{}.{}", id, e),
                None => format!("{}.vrm-motion", id),
            };
            AuthoredMotionInfo {
                motion_id: id.to_string(),
                name: name.to_string(),
                file,
                duration: *dur,
                fade_in: *fin,
                fade_out: *fout,
            }
        })
        .collect();

    // 2. 追加 .fbx/.vrma 文件中未在预定义列表的动作（如 Angry/Excited/Falling/VRMA_01 等）
    //    motion_id 用小写文件名，name 用友好显示名，duration=0（未知，前端显示 0.0s）
    let predefined_ids: std::collections::HashSet<&str> = VRM_BUILTIN_MOTIONS
        .iter()
        .map(|(id, _, _, _, _)| *id)
        .collect();
    for (clip_name, ext) in &available_clips {
        if !predefined_ids.contains(clip_name.as_str()) {
            builtin_motions.push(AuthoredMotionInfo {
                motion_id: clip_name.clone(),
                name: friendly_animation_name(clip_name),
                file: format!("{}.{}", clip_name, ext),
                duration: 0.0,
                fade_in: 0.3,
                fade_out: 0.3,
            });
        }
    }

    Ok(MotionCapabilities {
        available: true,
        mode: mode.to_string(),
        group: MOTION_GROUP.to_string(),
        max_prompt_length: MAX_PROMPT_LENGTH,
        builtin_motions,
        authored_motions: Vec::new(),
    })
}

/// 判断 motion_name 是否是已知动作（用于 host.rs 的请求校验）。
///
/// 校验规则：
///   1. 在 VRM_BUILTIN_MOTIONS 列表中（程序化动作）
///   2. 在 resources/pet/animations/ 下的 .fbx/.vrma 文件中（clip 动作）
///   3. 以 "promptsoul_ai_" 前缀开头（历史 AI 生成动作，前端再校验是否存在）
///
/// 此函数不读盘 authored 目录（VRM 模型不再支持 AI 生成），仅做名称前缀校验。
/// 前端 Pet.vue 收到事件后会再校验模型是否真的有此动作。
pub fn is_known_motion_name(app: &tauri::AppHandle, name: &str) -> bool {
    // 程序化动作
    if VRM_BUILTIN_MOTIONS.iter().any(|(id, _, _, _, _)| *id == name) {
        return true;
    }
    // clip 动作（.fbx / .vrma 文件）
    if vrm_resources::list_available_animations(app).iter().any(|n| n == name) {
        return true;
    }
    // 历史 AI 生成动作前缀（兼容旧数据，前端再校验存在性）
    if let Some(suffix) = name.strip_prefix("promptsoul_ai_") {
        if !suffix.is_empty() {
            return true;
        }
    }
    false
}
