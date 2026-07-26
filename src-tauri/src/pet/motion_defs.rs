// =====================================================================
//  pet/motion_defs.rs
//  ---------------------------------------------------------------------
//  内置动作定义（从 promptsoul-main/motion-defs/hiyori_pro_t11.ts 移植）。
//
//  每个动作 = (duration, curves[])，curve = (parameterId, keyframes[])
//  这里用 Rust 数据结构直接表达，编译期就完成构造，运行时零开销。
//
//  支持的 emotion 别名（用于 HostAPI request_pet_motion）：
//    happy / wink / nod / thinking / surprised / shy / shakehead / neutral
// =====================================================================

use crate::pet::motion_doc::{build_curve, build_motion, MotionDefinitions, MOTION_GROUP};

/// Hiyori 模型的 7 个内置动作定义。
///
/// 这些动作的参数 ID 来自 Hiyori 模型的 .cdi3.json + .model3.json，
/// 不可跨模型复用（其他模型需要新的 motion_defs 模块）。
pub fn hiyori_motions() -> MotionDefinitions {
    let mut motions: Vec<(String, _)> = Vec::new();
    let mut manifest: Vec<_> = Vec::new();

    // ---- happy 开心 (3.0s) ----
    let duration = 3.0;
    motions.push((
        "hiyori_happy".to_string(),
        build_motion(
            duration,
            vec![
                build_curve("ParamAngleY", &[(0.0, 0.0), (0.4, 12.0), (0.8, -8.0), (1.2, 10.0), (1.6, -6.0), (2.2, 4.0), (duration, 0.0)]),
                build_curve("ParamAngleZ", &[(0.0, 0.0), (0.6, -8.0), (1.4, 8.0), (2.2, -3.0), (duration, 0.0)]),
                build_curve("ParamBodyAngleY", &[(0.0, 0.0), (0.4, 6.0), (0.8, -3.0), (1.2, 6.0), (1.6, -2.0), (2.2, 3.0), (duration, 0.0)]),
                build_curve("ParamBodyAngleZ", &[(0.0, 0.0), (0.7, -5.0), (1.5, 5.0), (2.3, -2.0), (duration, 0.0)]),
                build_curve("ParamEyeLSmile", &[(0.0, 0.0), (0.3, 1.0), (2.4, 1.0), (duration, 0.0)]),
                build_curve("ParamEyeRSmile", &[(0.0, 0.0), (0.3, 1.0), (2.4, 1.0), (duration, 0.0)]),
                build_curve("ParamEyeLOpen", &[(0.0, 1.0), (0.3, 0.0), (2.4, 0.0), (duration, 1.0)]),
                build_curve("ParamEyeROpen", &[(0.0, 1.0), (0.3, 0.0), (2.4, 0.0), (duration, 1.0)]),
                build_curve("ParamBrowLY", &[(0.0, 0.0), (0.3, 0.6), (2.4, 0.6), (duration, 0.0)]),
                build_curve("ParamBrowRY", &[(0.0, 0.0), (0.3, 0.6), (2.4, 0.6), (duration, 0.0)]),
                build_curve("ParamCheek", &[(0.0, 0.0), (0.3, 0.8), (2.4, 0.8), (duration, 0.0)]),
                build_curve("ParamMouthForm", &[(0.0, 1.0), (duration, 1.0)]),
                build_curve("ParamMouthOpenY", &[(0.0, 0.0), (0.35, 0.8), (0.9, 0.4), (1.3, 0.7), (2.0, 0.5), (2.6, 0.0), (duration, 0.0)]),
                build_curve("ParamShoulder", &[(0.0, 0.0), (0.4, 0.8), (0.9, 0.2), (1.3, 0.7), (2.0, 0.3), (2.6, 0.0), (duration, 0.0)]),
                build_curve("ParamHairAhoge", &[(0.0, 0.0), (0.5, 6.0), (1.1, -5.0), (1.7, 4.0), (2.3, -2.0), (duration, 0.0)]),
            ],
        ),
    ));
    manifest.push(("hiyori_happy".to_string(), "开心".to_string(), 0.5, 0.5));

    // ---- wink 眨眼 (2.0s) ----
    let duration = 2.0;
    motions.push((
        "hiyori_wink".to_string(),
        build_motion(
            duration,
            vec![
                build_curve("ParamEyeROpen", &[(0.0, 1.0), (0.3, 0.0), (1.2, 0.0), (1.5, 1.0), (duration, 1.0)]),
                build_curve("ParamEyeRSmile", &[(0.0, 0.0), (0.3, 1.0), (1.2, 1.0), (1.5, 0.0), (duration, 0.0)]),
                build_curve("ParamEyeLOpen", &[(0.0, 1.0), (duration, 1.0)]),
                build_curve("ParamBrowRY", &[(0.0, 0.0), (0.3, -0.3), (1.2, -0.3), (1.6, 0.0), (duration, 0.0)]),
                build_curve("ParamAngleX", &[(0.0, 0.0), (0.35, 6.0), (1.3, 6.0), (duration, 0.0)]),
                build_curve("ParamAngleZ", &[(0.0, 0.0), (0.35, -12.0), (1.3, -12.0), (duration, 0.0)]),
                build_curve("ParamBodyAngleZ", &[(0.0, 0.0), (0.4, -4.0), (1.3, -4.0), (duration, 0.0)]),
                build_curve("ParamMouthForm", &[(0.0, 1.0), (duration, 1.0)]),
                build_curve("ParamMouthOpenY", &[(0.0, 0.0), (0.35, 0.5), (1.2, 0.3), (1.7, 0.0), (duration, 0.0)]),
            ],
        ),
    ));
    manifest.push(("hiyori_wink".to_string(), "眨眼".to_string(), 0.5, 0.5));

    // ---- nod 点头 (2.2s) ----
    let duration = 2.2;
    motions.push((
        "hiyori_nod".to_string(),
        build_motion(
            duration,
            vec![
                build_curve("ParamAngleY", &[(0.0, 0.0), (0.35, -22.0), (0.7, -4.0), (1.0, -18.0), (1.5, 0.0), (duration, 0.0)]),
                build_curve("ParamBodyAngleY", &[(0.0, 0.0), (0.4, -3.0), (1.1, -2.0), (1.6, 0.0), (duration, 0.0)]),
                build_curve("ParamEyeLOpen", &[(0.0, 1.0), (0.35, 0.55), (0.7, 0.9), (1.0, 0.6), (1.5, 1.0), (duration, 1.0)]),
                build_curve("ParamEyeROpen", &[(0.0, 1.0), (0.35, 0.55), (0.7, 0.9), (1.0, 0.6), (1.5, 1.0), (duration, 1.0)]),
                build_curve("ParamBrowLY", &[(0.0, 0.0), (0.35, 0.3), (1.5, 0.0), (duration, 0.0)]),
                build_curve("ParamBrowRY", &[(0.0, 0.0), (0.35, 0.3), (1.5, 0.0), (duration, 0.0)]),
                build_curve("ParamMouthForm", &[(0.0, 1.0), (duration, 1.0)]),
            ],
        ),
    ));
    manifest.push(("hiyori_nod".to_string(), "点头".to_string(), 0.4, 0.5));

    // ---- thinking 思考 (4.0s) ----
    let duration = 4.0;
    motions.push((
        "hiyori_thinking".to_string(),
        build_motion(
            duration,
            vec![
                build_curve("ParamAngleX", &[(0.0, 0.0), (0.8, -12.0), (3.2, -12.0), (duration, 0.0)]),
                build_curve("ParamAngleY", &[(0.0, 0.0), (0.8, 6.0), (3.2, 6.0), (duration, 0.0)]),
                build_curve("ParamAngleZ", &[(0.0, 0.0), (0.8, 14.0), (3.2, 14.0), (duration, 0.0)]),
                build_curve("ParamEyeBallX", &[(0.0, 0.0), (0.7, -0.8), (2.0, -0.8), (2.4, -0.5), (3.2, -0.8), (duration, 0.0)]),
                build_curve("ParamEyeBallY", &[(0.0, 0.0), (0.7, 0.7), (3.2, 0.7), (duration, 0.0)]),
                build_curve("ParamEyeLOpen", &[(0.0, 1.0), (0.8, 0.75), (3.2, 0.75), (duration, 1.0)]),
                build_curve("ParamEyeROpen", &[(0.0, 1.0), (0.8, 0.75), (3.2, 0.75), (duration, 1.0)]),
                build_curve("ParamBrowLY", &[(0.0, 0.0), (0.8, -0.3), (3.2, -0.3), (duration, 0.0)]),
                build_curve("ParamBrowRY", &[(0.0, 0.0), (0.8, -0.3), (3.2, -0.3), (duration, 0.0)]),
                build_curve("ParamBrowLForm", &[(0.0, 0.0), (0.8, -0.7), (3.2, -0.7), (duration, 0.0)]),
                build_curve("ParamBrowRForm", &[(0.0, 0.0), (0.8, -0.7), (3.2, -0.7), (duration, 0.0)]),
                build_curve("ParamBrowLAngle", &[(0.0, 0.0), (0.8, -0.5), (3.2, -0.5), (duration, 0.0)]),
                build_curve("ParamBrowRAngle", &[(0.0, 0.0), (0.8, -0.5), (3.2, -0.5), (duration, 0.0)]),
                build_curve("ParamMouthForm", &[(0.0, 1.0), (0.8, -1.2), (3.2, -1.2), (duration, 1.0)]),
                build_curve("ParamMouthOpenY", &[(0.0, 0.0), (duration, 0.0)]),
                build_curve("ParamBodyAngleZ", &[(0.0, 0.0), (0.9, 6.0), (3.2, 6.0), (duration, 0.0)]),
            ],
        ),
    ));
    manifest.push(("hiyori_thinking".to_string(), "思考".to_string(), 0.5, 0.5));

    // ---- surprised 惊讶 (2.5s) ----
    let duration = 2.5;
    motions.push((
        "hiyori_surprised".to_string(),
        build_motion(
            duration,
            vec![
                build_curve("ParamEyeLOpen", &[(0.0, 1.0), (0.15, 1.2), (1.4, 1.2), (2.0, 1.0), (duration, 1.0)]),
                build_curve("ParamEyeROpen", &[(0.0, 1.0), (0.15, 1.2), (1.4, 1.2), (2.0, 1.0), (duration, 1.0)]),
                build_curve("ParamBrowLY", &[(0.0, 0.0), (0.15, 1.0), (1.4, 1.0), (2.0, 0.0), (duration, 0.0)]),
                build_curve("ParamBrowRY", &[(0.0, 0.0), (0.15, 1.0), (1.4, 1.0), (2.0, 0.0), (duration, 0.0)]),
                build_curve("ParamBrowLForm", &[(0.0, 0.0), (0.15, 0.3), (1.4, 0.3), (2.0, 0.0), (duration, 0.0)]),
                build_curve("ParamBrowRForm", &[(0.0, 0.0), (0.15, 0.2), (1.4, 0.2), (2.0, 0.0), (duration, 0.0)]),
                build_curve("ParamMouthForm", &[(0.0, 1.0), (0.15, -1.5), (1.4, -1.5), (2.1, 1.0), (duration, 1.0)]),
                build_curve("ParamMouthOpenY", &[(0.0, 0.0), (0.15, 0.9), (1.4, 0.8), (2.1, 0.0), (duration, 0.0)]),
                build_curve("ParamAngleY", &[(0.0, 0.0), (0.15, 18.0), (0.5, 12.0), (1.4, 12.0), (2.1, 0.0), (duration, 0.0)]),
                build_curve("ParamBodyAngleY", &[(0.0, 0.0), (0.18, 8.0), (1.4, 6.0), (2.2, 0.0), (duration, 0.0)]),
                build_curve("ParamShoulder", &[(0.0, 0.0), (0.15, 1.0), (1.4, 0.8), (2.1, 0.0), (duration, 0.0)]),
                build_curve("ParamHairAhoge", &[(0.0, 0.0), (0.2, 8.0), (0.6, -6.0), (1.0, 4.0), (1.5, 0.0), (duration, 0.0)]),
            ],
        ),
    ));
    manifest.push(("hiyori_surprised".to_string(), "惊讶".to_string(), 0.2, 0.5));

    // ---- shy 害羞 (4.0s) ----
    let duration = 4.0;
    motions.push((
        "hiyori_shy".to_string(),
        build_motion(
            duration,
            vec![
                build_curve("ParamCheek", &[(0.0, 0.0), (0.6, 1.0), (3.4, 1.0), (duration, 0.0)]),
                build_curve("ParamAngleX", &[(0.0, 0.0), (0.8, 10.0), (2.0, 6.0), (3.3, 9.0), (duration, 0.0)]),
                build_curve("ParamAngleY", &[(0.0, 0.0), (0.7, -14.0), (3.3, -12.0), (duration, 0.0)]),
                build_curve("ParamAngleZ", &[(0.0, 0.0), (0.9, 7.0), (2.2, 4.0), (3.3, 7.0), (duration, 0.0)]),
                build_curve("ParamEyeBallX", &[(0.0, 0.0), (0.7, 0.6), (2.0, 0.4), (3.3, 0.6), (duration, 0.0)]),
                build_curve("ParamEyeBallY", &[(0.0, 0.0), (0.7, -0.6), (3.3, -0.5), (duration, 0.0)]),
                build_curve("ParamEyeLOpen", &[(0.0, 1.0), (0.7, 0.65), (3.3, 0.65), (duration, 1.0)]),
                build_curve("ParamEyeROpen", &[(0.0, 1.0), (0.7, 0.65), (3.3, 0.65), (duration, 1.0)]),
                build_curve("ParamEyeLSmile", &[(0.0, 0.0), (0.7, 0.5), (3.3, 0.5), (duration, 0.0)]),
                build_curve("ParamEyeRSmile", &[(0.0, 0.0), (0.7, 0.5), (3.3, 0.5), (duration, 0.0)]),
                build_curve("ParamBrowLY", &[(0.0, 0.0), (0.7, -0.2), (3.3, -0.2), (duration, 0.0)]),
                build_curve("ParamBrowRY", &[(0.0, 0.0), (0.7, -0.2), (3.3, -0.2), (duration, 0.0)]),
                build_curve("ParamBrowLForm", &[(0.0, 0.0), (0.7, -0.6), (3.3, -0.6), (duration, 0.0)]),
                build_curve("ParamBrowRForm", &[(0.0, 0.0), (0.7, -0.6), (3.3, -0.6), (duration, 0.0)]),
                build_curve("ParamMouthForm", &[(0.0, 1.0), (0.7, 0.3), (3.3, 0.3), (duration, 1.0)]),
                build_curve("ParamMouthOpenY", &[(0.0, 0.0), (0.7, 0.15), (3.3, 0.1), (duration, 0.0)]),
                build_curve("ParamBodyAngleZ", &[(0.0, 0.0), (1.0, -6.0), (2.2, -3.0), (3.4, -6.0), (duration, 0.0)]),
                build_curve("ParamShoulder", &[(0.0, 0.0), (0.7, 0.5), (3.3, 0.5), (duration, 0.0)]),
            ],
        ),
    ));
    manifest.push(("hiyori_shy".to_string(), "害羞".to_string(), 0.5, 0.5));

    // ---- shakehead 摇头 (2.4s) ----
    let duration = 2.4;
    motions.push((
        "hiyori_shakehead".to_string(),
        build_motion(
            duration,
            vec![
                build_curve("ParamAngleX", &[(0.0, 0.0), (0.3, -24.0), (0.7, 20.0), (1.1, -16.0), (1.5, 10.0), (1.9, 0.0), (duration, 0.0)]),
                build_curve("ParamBodyAngleX", &[(0.0, 0.0), (0.35, -4.0), (0.75, 4.0), (1.15, -3.0), (1.55, 2.0), (2.0, 0.0), (duration, 0.0)]),
                build_curve("ParamEyeLOpen", &[(0.0, 1.0), (0.3, 0.7), (1.5, 0.7), (1.9, 1.0), (duration, 1.0)]),
                build_curve("ParamEyeROpen", &[(0.0, 1.0), (0.3, 0.7), (1.5, 0.7), (1.9, 1.0), (duration, 1.0)]),
                build_curve("ParamBrowLForm", &[(0.0, 0.0), (0.3, -0.5), (1.6, -0.5), (2.1, 0.0), (duration, 0.0)]),
                build_curve("ParamBrowRForm", &[(0.0, 0.0), (0.3, -0.5), (1.6, -0.5), (2.1, 0.0), (duration, 0.0)]),
                build_curve("ParamMouthForm", &[(0.0, 1.0), (0.3, -0.8), (1.6, -0.8), (2.1, 1.0), (duration, 1.0)]),
            ],
        ),
    ));
    manifest.push(("hiyori_shakehead".to_string(), "摇头".to_string(), 0.4, 0.5));

    MotionDefinitions { motions, manifest }
}

/// emotion 别名 → 内置 motionId 映射。
///
/// 用于 HostAPI request_pet_motion：插件传 "happy"，映射到 "hiyori_happy"。
/// 中性 neutral 不对应具体动作，由前端直接调 Idle 组。
pub fn emotion_to_motion_id(emotion: &str) -> Option<&'static str> {
    match emotion.to_lowercase().as_str() {
        "happy" | "joy" | "smile" | "开心" | "喜ぶ" | "高兴" => Some("hiyori_happy"),
        "wink" | "眨眼" | "ウィンク" => Some("hiyori_wink"),
        "nod" | "点头" | "うなずき" => Some("hiyori_nod"),
        "thinking" | "think" | "思考" | "考え中" => Some("hiyori_thinking"),
        "surprised" | "surprise" | "惊讶" | "びっくり" => Some("hiyori_surprised"),
        "shy" | "害羞" | "照れる" => Some("hiyori_shy"),
        "shakehead" | "head_shake" | "摇头" | "首ふり" => Some("hiyori_shakehead"),
        // neutral 不映射到具体动作，返回 None，前端播放 idle
        "neutral" | "平静" | "クール" => None,
        // 直接传 motionId（hiyori_xxx 或 promptsoul_ai_xxx）也接受，
        // 由调用方判断；这里只处理别名。
        _ => None,
    }
}

/// 判断字符串是否是已知的动作名（emotion 别名或 motionId）。
pub fn is_known_motion(name: &str) -> bool {
    // neutral 是合法 emotion（清空表情回 idle），emotion_to_motion_id 返回 None 但仍需放行
    if name.eq_ignore_ascii_case("neutral") {
        return true;
    }
    if emotion_to_motion_id(name).is_some() {
        return true;
    }
    if name.starts_with("hiyori_") {
        return matches!(
            name,
            "hiyori_happy" | "hiyori_wink" | "hiyori_nod" | "hiyori_thinking" | "hiyori_surprised" | "hiyori_shy" | "hiyori_shakehead"
        );
    }
    // AI 生成动作的 ID 由 motion_store 负责校验
    false
}

/// 内置动作清单（用于前端展示按钮）
pub fn builtin_manifest() -> Vec<(String, String, f32, f32)> {
    hiyori_motions().manifest
}

/// 内置动作组名（始终为 PromptSoul，与 motion_store 协同）
pub fn builtin_group() -> &'static str {
    MOTION_GROUP
}
