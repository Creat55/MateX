// =====================================================================
//  pet/motion_doc.rs
//  ---------------------------------------------------------------------
//  Live2D Cubism 4 motion3.json 运行时格式 + 编译纯函数。
//
//  从 promptsoul-main/lib/server/motion-generator.ts 移植。
//  build_curve: 关键帧数组 → 贝塞尔曲线 Segments
//  build_motion: 曲线数组 + duration → 完整 motion3.json 文档
//
//  Segments 编码（Cubism 4 规范）：
//    前 2 个数 = 起点 [time, value]
//    之后每段以类型标记开头：
//      1 = 贝塞尔（6 个数：c1t, c1v, c2t, c2v, t, v）
//      0 = 线性（2 个数：t, v）
//      2 = 阶梯（2 个数：t, v）
//      3 = 反向阶梯（2 个数：t, v）
//    本实现只用贝塞尔（类型 1），用"三分点"自动估算控制柄：
//      delta = (right_time - left_time) / 3
//      c1 = (left_time + delta, left_value)
//      c2 = (right_time - delta, right_value)
// =====================================================================

use serde::{Deserialize, Serialize};

/// 动作帧率（所有关键帧时间 snap 到 1/FPS 秒）
pub const FPS: u32 = 30;
/// 唯一允许的 AI 写入动作组（绝不写 Action/Idle/Tap）
pub const MOTION_GROUP: &str = "PromptSoul";

/// 单条曲线文档（Cubism 4 格式，字段名与 JSON 规范对齐，保持 PascalCase）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(non_snake_case)]
pub struct MotionCurveDocument {
    pub Target: String, // 固定 "Parameter"
    pub Id: String,     // 参数 ID，如 "ParamAngleY"
    pub Segments: Vec<f32>,
}

/// 完整 motion3.json 文档
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(non_snake_case)]
pub struct MotionDocument {
    pub Version: u32,
    pub Meta: MotionMeta,
    pub Curves: Vec<MotionCurveDocument>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(non_snake_case)]
pub struct MotionMeta {
    pub Duration: f32,
    pub Fps: u32,
    pub Loop: bool,
    pub AreBeziersRestricted: bool,
    pub CurveCount: usize,
    pub TotalSegmentCount: usize,
    pub TotalPointCount: usize,
    pub UserDataCount: u32,
    pub TotalUserDataSize: u32,
}

/// 关键帧：(时间秒, 值)
pub type Keyframe = (f32, f32);

/// 把时间 snap 到 1/FPS 秒精度（避免浮点累积误差）
fn snap(time: f32) -> f32 {
    let snapped = (time * FPS as f32).round() / FPS as f32;
    // 保留 3 位小数，与 TS 版本对齐
    let trimmed = (snapped * 1000.0).round() / 1000.0;
    trimmed
}

/// 构建单条曲线：参数 ID + 关键帧数组 → MotionCurveDocument
///
/// 自动用"三分点"估算贝塞尔控制柄，生成 Cubism 4 Segments 数组。
/// 关键帧时间必须严格递增，否则 panic（编程错误，应在定义阶段校验）。
pub fn build_curve(parameter_id: &str, keyframes: &[Keyframe]) -> MotionCurveDocument {
    assert!(!keyframes.is_empty(), "curve needs at least one keyframe: {}", parameter_id);

    let normalized: Vec<Keyframe> = keyframes
        .iter()
        .map(|(t, v)| (snap(*t), (*v * 1000.0).round() / 1000.0))
        .collect();

    let mut segments: Vec<f32> = vec![normalized[0].0, normalized[0].1];
    for i in 1..normalized.len() {
        let (left_time, left_value) = normalized[i - 1];
        let (right_time, right_value) = normalized[i];
        assert!(right_time > left_time, "curve {} keyframe times must increase", parameter_id);
        let delta = (right_time - left_time) / 3.0;
        segments.push(1.0); // 贝塞尔类型标记
        // 三分点估算控制柄：c1 = left + delta, c2 = right - delta
        // round(x * 1000) / 1000 用于对齐到 3 位小数，必须先加再乘
        segments.push(((left_time + delta) * 1000.0).round() / 1000.0);
        segments.push(left_value);
        segments.push(((right_time - delta) * 1000.0).round() / 1000.0);
        segments.push(right_value);
        segments.push(right_time);
        segments.push(right_value);
    }

    MotionCurveDocument {
        Target: "Parameter".to_string(),
        Id: parameter_id.to_string(),
        Segments: segments,
    }
}

/// 构建完整 motion3.json 文档：duration + curves
///
/// 计算 TotalSegmentCount / TotalPointCount 时遍历所有曲线的 Segments 数组。
/// 贝塞尔段（类型 1）占 7 个数（1 标记 + 6 坐标），贡献 3 个点；
/// 线性/阶梯段（类型 0/2/3）占 3 个数（1 标记 + 2 坐标），贡献 1 个点。
pub fn build_motion(duration: f32, curves: Vec<MotionCurveDocument>) -> MotionDocument {
    let mut total_segments = 0usize;
    let mut total_points = 0usize;
    for curve in &curves {
        total_points += 1; // 起点
        let mut i = 2; // 跳过起点 [time, value]
        while i < curve.Segments.len() {
            total_segments += 1;
            let marker = curve.Segments[i];
            if (marker - 1.0).abs() < 0.5 {
                // 贝塞尔
                total_points += 3;
                i += 7;
            } else {
                // 线性/阶梯
                total_points += 1;
                i += 3;
            }
        }
    }

    MotionDocument {
        Version: 3,
        Meta: MotionMeta {
            Duration: snap(duration),
            Fps: FPS,
            Loop: false,
            AreBeziersRestricted: true,
            CurveCount: curves.len(),
            TotalSegmentCount: total_segments,
            TotalPointCount: total_points,
            UserDataCount: 0,
            TotalUserDataSize: 0,
        },
        Curves: curves,
    }
}

/// 动作清单条目：(motionId, 显示名, fadeIn, fadeOut)
pub type MotionManifestEntry = (String, String, f32, f32);

/// 内置动作定义集合（motionId → MotionDocument）+ 清单
pub struct MotionDefinitions {
    pub motions: Vec<(String, MotionDocument)>,
    pub manifest: Vec<MotionManifestEntry>,
}
