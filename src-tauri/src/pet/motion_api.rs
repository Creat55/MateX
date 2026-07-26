// =====================================================================
//  pet/motion_api.rs
//  ---------------------------------------------------------------------
//  AI 动作生成（从 promptsoul-main/lib/server/motion-authoring.ts + motion-api.ts 移植）。
//
//  流程：
//    1. 加载模型 profile（脱敏 catalog：c01/c02... + 范围 + base）
//    2. 构造 system prompt，要求 AI 严格返回 JSON spec
//    3. 调用 provider.call_chat_completions
//    4. 解析 AI 输出为 NormalizedMotionSpec（严格 JSON 扫描 + 校验）
//    5. 编译 spec → MotionDocument（归一化值 → 真实参数）
//    6. 校验编译结果（起止值=base、范围、时间递增）
//    7. 落盘到 motion/authored/ + 重建 model3.json
//
//  AI 输出格式（NormalizedMotionSpec）：
//    {
//      "id": "promptsoul_ai_<12hex>",
//      "name": "动作名",
//      "duration": 3.0,
//      "fadeIn": 0.5,
//      "fadeOut": 0.5,
//      "curves": [
//        { "control": "c01", "keyframes": [[0,0], [0.5,1], [3,0]] }
//      ]
//    }
//  或 {"status": "unsupported"} 表示无法生成
// =====================================================================

use serde::{Deserialize, Serialize};

use crate::config::PetConfig;
use crate::pet::motion_doc::{build_curve, build_motion, MOTION_GROUP};
use crate::pet::motion_store::{
    self, generate_authored_motion_id, load_model_profile, save_authored_motion,
    ModelProfile, MAX_AUTHORED_MOTIONS,
};
use crate::pet::provider::{self, ChatMessage, ProviderError};

/// 安全约束（与 PromptSoul 上游一致）
const MIN_DURATION: f32 = 0.5;
const MAX_DURATION: f32 = 8.0;
const MIN_FADE: f32 = 0.2;
const MAX_FADE: f32 = 0.5;
const MAX_CURVES: usize = 24;
const MAX_KEYFRAMES_PER_CURVE: usize = 24;
const MAX_TOTAL_KEYFRAMES: usize = 256;
const MAX_PROMPT_LENGTH: usize = 1000;

/// 动作生成结果
#[derive(Debug, Clone, Serialize)]
pub struct GenerateMotionResult {
    pub motion_id: String,
    pub name: String,
    pub duration: f32,
    pub message: String,
    pub unsupported: bool,
}

/// 动作生成错误
#[derive(Debug, thiserror::Error)]
pub enum MotionApiError {
    #[error("invalid prompt: {0}")]
    InvalidPrompt(String),
    #[error("motion limit reached (max {0})")]
    LimitReached(usize),
    #[error("AI returned unsupported: {0}")]
    Unsupported(String),
    #[error("invalid motion spec: {0}")]
    InvalidSpec(String),
    #[error("motion not feasible with this model's safe controls")]
    NotFeasible,
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("model not ready: {0}")]
    ModelNotReady(String),
}

/// 归一化关键帧：(time, value)，value ∈ [-1, 1]
type NormalizedKeyframe = (f32, f32);

/// 归一化曲线 spec（AI 输出格式）
#[derive(Debug, Clone, Serialize, Deserialize)]
struct NormalizedCurveSpec {
    control: String, // c01, c02, ...
    keyframes: Vec<NormalizedKeyframe>,
}

/// 归一化动作 spec（AI 输出格式）
#[derive(Debug, Clone, Serialize, Deserialize)]
struct NormalizedMotionSpec {
    id: Option<String>,
    name: String,
    duration: f32,
    #[serde(rename = "fadeIn")]
    fade_in: f32,
    #[serde(rename = "fadeOut")]
    fade_out: f32,
    curves: Vec<NormalizedCurveSpec>,
}

/// 编译后的关键帧：(time, real_value)
type CompiledKeyframe = (f32, f32);

/// 编译后的曲线：(parameter_id, keyframes)
type CompiledCurve = (String, Vec<CompiledKeyframe>);

/// 生成新动作
pub async fn generate_motion(
    app: &tauri::AppHandle,
    config: &PetConfig,
    model_name: &str,
    prompt: &str,
) -> Result<GenerateMotionResult, MotionApiError> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(MotionApiError::InvalidPrompt("prompt is empty".into()));
    }
    if prompt.len() > MAX_PROMPT_LENGTH {
        return Err(MotionApiError::InvalidPrompt(format!(
            "prompt too long (max {} chars)",
            MAX_PROMPT_LENGTH
        )));
    }

    // 检查 AI 配置
    if config.ai.api_key.trim().is_empty() {
        return Err(MotionApiError::Provider(ProviderError::NotConfigured));
    }

    // 检查数量上限
    let existing = motion_store::list_authored_motions(app, model_name)?;
    if existing.len() >= MAX_AUTHORED_MOTIONS {
        return Err(MotionApiError::LimitReached(MAX_AUTHORED_MOTIONS));
    }

    // 加载模型 profile
    let profile = load_model_profile(app, model_name)
        .map_err(|e| MotionApiError::ModelNotReady(e.to_string()))?;
    if profile.controls.is_empty() {
        return Err(MotionApiError::ModelNotReady("no controllable parameters found".into()));
    }

    // 构造 AI 请求
    let messages = build_motion_messages(&profile, prompt);
    let content = provider::call_chat_completions(
        &config.ai,
        &messages,
        Some(provider::default_motion_timeout()),
    )
    .await?;

    // 解析 AI 输出
    let spec = parse_motion_spec(&content)?;

    // 检查 unsupported
    if spec.is_none() {
        return Ok(GenerateMotionResult {
            motion_id: String::new(),
            name: String::new(),
            duration: 0.0,
            message: "AI 判断此动作无法用当前模型的安全控制项自然实现。".to_string(),
            unsupported: true,
        });
    }
    let spec = spec.unwrap();

    // 校验 + 编译
    let compiled = compile_spec(&spec, &profile)?;
    validate_compiled_spec(&compiled, &profile, spec.duration)?;

    // 生成 motionId + MotionDocument
    let motion_id = generate_authored_motion_id(&spec.name);
    let curves: Vec<_> = compiled
        .iter()
        .map(|(pid, keyframes)| build_curve(pid, keyframes))
        .collect();
    let doc = build_motion(spec.duration, curves);

    // 落盘
    let motion_name = spec.name.clone();
    save_authored_motion(app, model_name, &motion_id, &motion_name, &doc)?;

    Ok(GenerateMotionResult {
        motion_id,
        name: motion_name,
        duration: spec.duration,
        message: format!("已生成动作「{}」", spec.name),
        unsupported: false,
    })
}

/// 构造发给 AI 的 messages
fn build_motion_messages(profile: &ModelProfile, prompt: &str) -> Vec<ChatMessage> {
    // 脱敏 catalog：只暴露 c01/c02... + displayName + 归一化范围说明
    let catalog: Vec<String> = profile
        .controls
        .iter()
        .map(|c| {
            format!(
                "- {}: \"{}\" (base={}, 输入范围 [-1, 1]，-1→{}、+1→{})",
                c.token, c.display_name, c.base, c.minimum, c.maximum
            )
        })
        .collect();

    let system = format!(
        r#"你是 Live2D 动作设计师。基于以下脱敏控制项，为桌面伴侣设计一个简短自然的动作。

控制项（不透明 token，你不知道真实参数 ID）：
{}

约束：
- duration ∈ [{}, {}] 秒
- fadeIn/fadeOut ∈ [{}, {}] 秒
- 曲线数 1..={}
- 每条曲线关键帧 3..={}
- 总关键帧 ≤ {}
- 关键帧 time ∈ [0, duration] 严格递增
- 关键帧 value ∈ [-1, 1]，归一化值
- 起止关键帧必须为 0（动作结束后回到 base）
- 不允许 no-op 曲线（中间必须有非零值）

输出格式（严格 JSON，不要 markdown 包裹）：
  {{"name":"动作名(1-64字符)","duration":3.0,"fadeIn":0.5,"fadeOut":0.5,
    "curves":[{{"control":"c01","keyframes":[[0,0],[0.3,0.5],[1,0]]}}]}}

如果无法用给定控制项自然实现用户请求的动作，返回：
  {{"status":"unsupported"}}

用户请求：{}"#,
        catalog.join("\n"),
        MIN_DURATION,
        MAX_DURATION,
        MIN_FADE,
        MAX_FADE,
        MAX_CURVES,
        MAX_KEYFRAMES_PER_CURVE,
        MAX_TOTAL_KEYFRAMES,
        prompt
    );

    vec![ChatMessage {
        role: "system".into(),
        content: system,
    }]
}

/// 解析 AI 输出为 NormalizedMotionSpec
///
/// 返回 Ok(None) 表示 AI 返回 {"status":"unsupported"}
fn parse_motion_spec(content: &str) -> Result<Option<NormalizedMotionSpec>, MotionApiError> {
    let trimmed = content.trim();

    // 尝试直接解析
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return parse_value(&v);
    }

    // 尝试从 ```json``` 包裹中提取
    if let Some(json_str) = extract_code_block(trimmed) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json_str) {
            return parse_value(&v);
        }
    }

    // 尝试从文本中提取第一个 {...} 块
    if let Some(json_str) = extract_first_json_object(trimmed) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json_str) {
            return parse_value(&v);
        }
    }

    Err(MotionApiError::InvalidSpec("AI output is not valid JSON".into()))
}

fn parse_value(v: &serde_json::Value) -> Result<Option<NormalizedMotionSpec>, MotionApiError> {
    let obj = v
        .as_object()
        .ok_or_else(|| MotionApiError::InvalidSpec("AI output is not a JSON object".into()))?;

    // 检查 unsupported
    if obj.get("status").and_then(|s| s.as_str()) == Some("unsupported") {
        return Ok(None);
    }

    let spec: NormalizedMotionSpec = serde_json::from_value(v.clone())
        .map_err(|e| MotionApiError::InvalidSpec(format!("spec schema invalid: {}", e)))?;

    Ok(Some(spec))
}

/// 把归一化 spec 编译为真实参数的曲线
///
/// value = normalized >= 0
///   ? base + normalized * (maximum - base)
///   : base + (-normalized) * (minimum - base)
fn compile_spec(
    spec: &NormalizedMotionSpec,
    profile: &ModelProfile,
) -> Result<Vec<CompiledCurve>, MotionApiError> {
    // 校验 duration
    if spec.duration < MIN_DURATION || spec.duration > MAX_DURATION {
        return Err(MotionApiError::InvalidSpec(format!(
            "duration {} out of range [{}, {}]",
            spec.duration, MIN_DURATION, MAX_DURATION
        )));
    }
    if spec.fade_in < MIN_FADE || spec.fade_in > MAX_FADE {
        return Err(MotionApiError::InvalidSpec(format!(
            "fadeIn {} out of range [{}, {}]",
            spec.fade_in, MIN_FADE, MAX_FADE
        )));
    }
    if spec.fade_out < MIN_FADE || spec.fade_out > MAX_FADE {
        return Err(MotionApiError::InvalidSpec(format!(
            "fadeOut {} out of range [{}, {}]",
            spec.fade_out, MIN_FADE, MAX_FADE
        )));
    }
    if spec.name.trim().is_empty() || spec.name.len() > 64 {
        return Err(MotionApiError::InvalidSpec("name must be 1-64 chars".into()));
    }
    if spec.curves.is_empty() || spec.curves.len() > MAX_CURVES {
        return Err(MotionApiError::InvalidSpec(format!(
            "curves count {} out of range [1, {}]",
            spec.curves.len(),
            MAX_CURVES
        )));
    }

    let mut total_keyframes = 0usize;
    let mut compiled = Vec::with_capacity(spec.curves.len());

    for curve in &spec.curves {
        // 查找 control token
        let control = profile
            .controls
            .iter()
            .find(|c| c.token == curve.control)
            .ok_or_else(|| MotionApiError::InvalidSpec(format!("unknown control: {}", curve.control)))?;

        // 校验 keyframes
        let kf = &curve.keyframes;
        if kf.len() < 3 || kf.len() > MAX_KEYFRAMES_PER_CURVE {
            return Err(MotionApiError::InvalidSpec(format!(
                "curve {} keyframes count {} out of range [3, {}]",
                curve.control,
                kf.len(),
                MAX_KEYFRAMES_PER_CURVE
            )));
        }
        total_keyframes += kf.len();
        if total_keyframes > MAX_TOTAL_KEYFRAMES {
            return Err(MotionApiError::InvalidSpec(format!(
                "total keyframes {} exceeds max {}",
                total_keyframes, MAX_TOTAL_KEYFRAMES
            )));
        }

        // 时间严格递增 + 范围 [0, duration]
        let mut last_time = -1.0f32;
        let mut real_keyframes = Vec::with_capacity(kf.len());
        for (t, v) in kf {
            if *t < 0.0 || *t > spec.duration {
                return Err(MotionApiError::InvalidSpec(format!(
                    "curve {} keyframe time {} out of range [0, {}]",
                    curve.control, t, spec.duration
                )));
            }
            if *t <= last_time {
                return Err(MotionApiError::InvalidSpec(format!(
                    "curve {} keyframe times must strictly increase",
                    curve.control
                )));
            }
            if *v < -1.0 || *v > 1.0 {
                return Err(MotionApiError::InvalidSpec(format!(
                    "curve {} keyframe value {} out of range [-1, 1]",
                    curve.control, v
                )));
            }
            last_time = *t;

            // 归一化值 → 真实值
            let real_value = if *v >= 0.0 {
                control.base + *v * (control.maximum - control.base)
            } else {
                control.base + (-*v) * (control.minimum - control.base)
            };
            real_keyframes.push((*t, real_value));
        }

        compiled.push((control.parameter_id.clone(), real_keyframes));
    }

    Ok(compiled)
}

/// 校验编译后的 spec
///
/// 规则：
///   - 起止值必须等于 base（保证动作结束后回到基础姿势）
///   - 中间必须有非零值（禁止 no-op 曲线）
fn validate_compiled_spec(
    compiled: &[CompiledCurve],
    profile: &ModelProfile,
    _duration: f32,
) -> Result<(), MotionApiError> {
    for (pid, keyframes) in compiled {
        let control = profile
            .controls
            .iter()
            .find(|c| &c.parameter_id == pid)
            .ok_or_else(|| MotionApiError::InvalidSpec(format!("parameter {} not in profile", pid)))?;

        let first = keyframes.first().unwrap();
        let last = keyframes.last().unwrap();
        let eps = 1e-6;
        if (first.1 - control.base).abs() > eps {
            return Err(MotionApiError::InvalidSpec(format!(
                "curve {} start value {} != base {}",
                pid, first.1, control.base
            )));
        }
        if (last.1 - control.base).abs() > eps {
            return Err(MotionApiError::InvalidSpec(format!(
                "curve {} end value {} != base {}",
                pid, last.1, control.base
            )));
        }

        // 中间必须有非零值
        let has_nonzero = keyframes
            .iter()
            .skip(1)
            .take(keyframes.len().saturating_sub(2))
            .any(|(_, v)| (v - control.base).abs() > eps);
        if !has_nonzero {
            return Err(MotionApiError::InvalidSpec(format!("curve {} is no-op (all values = base)", pid)));
        }
    }
    Ok(())
}

fn extract_code_block(text: &str) -> Option<String> {
    let start = text.find("```")?;
    let after_start = &text[start + 3..];
    let after_lang = if after_start.trim_start().starts_with("json") {
        after_start.trim_start()[4..].trim_start()
    } else {
        after_start.trim_start()
    };
    let end = after_lang.find("```")?;
    Some(after_lang[..end].trim().to_string())
}

fn extract_first_json_object(text: &str) -> Option<String> {
    let start = text.find('{')?;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let bytes = text.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let c = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
        } else if c == b'"' {
            in_string = true;
        } else if c == b'{' {
            depth += 1;
        } else if c == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(text[start..=i].to_string());
            }
        }
        i += 1;
    }
    None
}

/// VRM 内置动作清单（motion_id, name, duration, fade_in, fade_out）
///
/// motion_id 必须与前端 vrm-pose.ts 的 MOTION_LIBRARY 键名一致，
/// 这样 pet_play_motion → pet-motion-request → Pet.vue playMotion → playVrmMotion 链路才能正确匹配。
/// duration/fadeIn/fadeOut 也与 MOTION_LIBRARY 对齐，保证前端显示与实际播放一致。
/// 循环动作（dance/sit）duration 标为 0.0，前端显示为 "0.0s"。
const VRM_BUILTIN_MOTIONS: &[(&str, &str, f32, f32, f32)] = &[
    ("wave", "Wave", 2.0, 0.25, 0.3),
    ("nod", "Nod", 0.8, 0.15, 0.2),
    ("shakehead", "Shake Head", 1.2, 0.2, 0.25),
    ("happy", "Happy", 1.5, 0.2, 0.3),
    ("shy", "Shy", 2.0, 0.3, 0.4),
    ("thinking", "Thinking", 2.5, 0.3, 0.4),
    ("surprised", "Surprised", 1.0, 0.1, 0.25),
    ("dance", "Dance", 0.0, 0.5, 0.5),
    ("sit", "Sit", 0.0, 0.5, 0.5),
    ("bow", "Bow", 1.5, 0.3, 0.4),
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

/// 列出所有可用动作（builtin + authored），用于前端 capabilities 接口
///
/// VRM 模型动作来源优先级：
///   1. Mixamo clip 动画（resources/pet/animations/<name>.fbx）—— 若存在则优先使用，
///      file 字段标为 "<name>.fbx"，前端据此走 playVrmClipMotion 路径
///   2. 程序化动作（vrm-pose.ts MOTION_LIBRARY）—— 无对应 .fbx 时回退使用，
///      file 字段标为 "<name>.vrm-motion"，前端走 playVrmMotion 路径
pub fn list_capabilities(
    app: &tauri::AppHandle,
    config: &PetConfig,
    model_name: &str,
) -> Result<motion_store::MotionCapabilities, std::io::Error> {
    let mode = if config.ai.api_key.trim().is_empty() {
        "demo"
    } else {
        "provider"
    };
    // VRM 模型：返回动作清单（优先 Mixamo clip，回退程序化动作）
    if motion_store::is_vrm_model(app, model_name) {
        // 扫描 resources/pet/animations/ 下已有的 .fbx/.vrma 动画（小写名 + 扩展名）
        let available_clips = motion_store::list_available_animations_with_ext(app);

        // 1. 先加入 10 个程序化预定义动作（若有同名 .fbx/.vrma 则标记为 clip）
        let mut builtin_motions: Vec<motion_store::AuthoredMotionInfo> = VRM_BUILTIN_MOTIONS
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
                motion_store::AuthoredMotionInfo {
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
                builtin_motions.push(motion_store::AuthoredMotionInfo {
                    motion_id: clip_name.clone(),
                    name: friendly_animation_name(clip_name),
                    file: format!("{}.{}", clip_name, ext),
                    duration: 0.0,
                    fade_in: 0.3,
                    fade_out: 0.3,
                });
            }
        }

        return Ok(motion_store::MotionCapabilities {
            available: true,
            mode: mode.to_string(),
            group: MOTION_GROUP.to_string(),
            max_prompt_length: MAX_PROMPT_LENGTH,
            builtin_motions,
            authored_motions: Vec::new(),
        });
    }
    let builtin = motion_store::list_builtin_motions();
    let authored = motion_store::list_authored_motions(app, model_name)?;
    Ok(motion_store::MotionCapabilities {
        available: true,
        mode: mode.to_string(),
        group: MOTION_GROUP.to_string(),
        max_prompt_length: MAX_PROMPT_LENGTH,
        builtin_motions: builtin,
        authored_motions: authored,
    })
}
