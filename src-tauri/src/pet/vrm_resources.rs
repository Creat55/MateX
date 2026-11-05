// =====================================================================
//  pet/vrm_resources.rs
//  ---------------------------------------------------------------------
//  VRM 模型与动画资源路径查找 + capabilities 数据结构。
//
//  职责：
//    1. 定位 resources/pet/models/ 下的 .vrm 模型文件
//    2. 定位 resources/pet/animations/ 下的 .fbx / .vrma 动画文件
//    3. 提供 capabilities 接口的数据结构（AuthoredMotionInfo / MotionCapabilities）
// =====================================================================

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

/// 已生成的动作元信息（前端展示用）
///
/// 名字保留 AuthoredMotionInfo 是历史命名，实际承载所有动作（builtin + 文件扫描）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthoredMotionInfo {
    pub motion_id: String,
    pub name: String,
    pub file: String,
    pub duration: f32,
    pub fade_in: f32,
    pub fade_out: f32,
}

/// 模型动作能力（前端 capabilities 接口返回）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MotionCapabilities {
    pub available: bool,
    /// "demo" | "provider"（AI 是否配置）
    pub mode: String,
    pub group: String,
    pub max_prompt_length: usize,
    pub builtin_motions: Vec<AuthoredMotionInfo>,
    /// 保留字段（VRM 模型目前无 authored 动作，恒为空）
    pub authored_motions: Vec<AuthoredMotionInfo>,
}

// ---------------------------------------------------------------------
//  模型路径查找
// ---------------------------------------------------------------------

/// 查找 models 根目录（resources/pet/models/）。
///
/// 搜索顺序：
///   1. exe 祖先目录中的 src-tauri/resources/pet/models 或 resources/pet/models
///      （dev 模式下 Tauri 不会自动同步新增 .vrm 到 target/debug/，必须读源码目录）
///   2. cwd 相对路径
///   3. Tauri resource_dir（build 产物路径）
pub fn find_models_root(app: &AppHandle) -> io::Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let mut current = exe_dir;
            for _ in 0..6 {
                let p1 = current.join("src-tauri").join("resources").join("pet").join("models");
                if p1.is_dir() {
                    return Ok(p1);
                }
                let p2 = current.join("resources").join("pet").join("models");
                if p2.is_dir() {
                    return Ok(p2);
                }
                match current.parent() {
                    Some(p) => current = p,
                    None => break,
                }
            }
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        let p1 = cwd.join("src-tauri").join("resources").join("pet").join("models");
        if p1.is_dir() {
            return Ok(p1);
        }
        let p2 = cwd.join("resources").join("pet").join("models");
        if p2.is_dir() {
            return Ok(p2);
        }
    }

    if let Ok(resource_dir) = app.path().resource_dir() {
        let models_dir = resource_dir.join("pet").join("models");
        if models_dir.is_dir() {
            return Ok(models_dir);
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "models root not found (searched: src-tauri/resources/pet/models, cwd, resource_dir)",
    ))
}

/// 查找 resources/pet/models/<model>/ 目录
pub fn find_resource_model_dir(app: &AppHandle, model_name: &str) -> io::Result<PathBuf> {
    let models_root = find_models_root(app)?;
    let model_dir = models_root.join(sanitize_model_name(model_name));
    if model_dir.exists() {
        return Ok(model_dir);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "model '{}' not found in {} (available: {})",
            model_name,
            models_root.display(),
            list_available_models(app).join(", ")
        ),
    ))
}

/// 列出 resources/pet/models/ 下所有可用 VRM 模型（.vrm 文件，返回不含扩展名的模型名）
pub fn list_available_models(app: &AppHandle) -> Vec<String> {
    let models_root = match find_models_root(app) {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(&models_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension() {
                    if ext.eq_ignore_ascii_case("vrm") {
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            out.push(stem.to_string());
                        }
                    }
                }
            }
        }
    }
    out.sort();
    out
}

// ---------------------------------------------------------------------
//  动画路径查找
// ---------------------------------------------------------------------

/// 查找 animations 根目录（resources/pet/animations/）。
///
/// 搜索策略与 find_models_root 一致，只是把 "models" 换成 "animations"。
/// 用于存放 Mixamo .fbx / .vrma 等动画资源。
pub fn find_animations_root(app: &AppHandle) -> io::Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let mut current = exe_dir;
            for _ in 0..6 {
                let p1 = current.join("src-tauri").join("resources").join("pet").join("animations");
                if p1.is_dir() {
                    return Ok(p1);
                }
                let p2 = current.join("resources").join("pet").join("animations");
                if p2.is_dir() {
                    return Ok(p2);
                }
                match current.parent() {
                    Some(p) => current = p,
                    None => break,
                }
            }
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        let p1 = cwd.join("src-tauri").join("resources").join("pet").join("animations");
        if p1.is_dir() {
            return Ok(p1);
        }
        let p2 = cwd.join("resources").join("pet").join("animations");
        if p2.is_dir() {
            return Ok(p2);
        }
    }

    if let Ok(resource_dir) = app.path().resource_dir() {
        let anim_dir = resource_dir.join("pet").join("animations");
        if anim_dir.is_dir() {
            return Ok(anim_dir);
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "animations root not found (searched: src-tauri/resources/pet/animations, cwd, resource_dir)",
    ))
}

/// 查找指定名称的动画文件绝对路径。
///
/// 在 resources/pet/animations/ 下按优先级查找（大小写不敏感）：
///   1. <name>.fbx（Mixamo 动画，优先）
///   2. <name>.vrma（VRM Animation，备选）
///   3. <Name>.fbx / <Name>.vrma（Mixamo 下载的文件名首字母常大写，做不敏感匹配）
pub fn find_animation_path(app: &AppHandle, name: &str) -> io::Result<PathBuf> {
    let anim_root = find_animations_root(app)?;
    let safe_name = sanitize_model_name(name);
    // 1. 先精确匹配（小写名）
    for ext in &["fbx", "vrma"] {
        let p = anim_root.join(format!("{}.{}", safe_name, ext));
        if p.is_file() {
            return Ok(p);
        }
    }
    // 2. 大小写不敏感匹配
    let target_lower = safe_name.to_lowercase();
    if let Ok(entries) = fs::read_dir(&anim_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext_ok = path
                .extension()
                .map(|e| e.eq_ignore_ascii_case("fbx") || e.eq_ignore_ascii_case("vrma"))
                .unwrap_or(false);
            if !ext_ok {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if stem.to_lowercase() == target_lower {
                    return Ok(path);
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "animation '{}' not found in {} (available: {})",
            name,
            anim_root.display(),
            list_available_animations(app).join(", ")
        ),
    ))
}

/// 列出 resources/pet/animations/ 下所有可用动画（.fbx / .vrma，返回小写文件名不含扩展名）
///
/// 返回小写名以与前端 motion_id（小写）对齐。
pub fn list_available_animations(app: &AppHandle) -> Vec<String> {
    list_available_animations_with_ext(app)
        .into_iter()
        .map(|(stem, _ext)| stem)
        .collect()
}

/// 列出 resources/pet/animations/ 下所有可用动画，返回 (stem_lower, ext) 元组列表。
///
/// ext 始终小写（"fbx" 或 "vrma"），用于后端构造正确的 file 字段。
pub fn list_available_animations_with_ext(app: &AppHandle) -> Vec<(String, String)> {
    let anim_root = match find_animations_root(app) {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(&anim_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(ext) = path.extension() {
                    let ext_str = ext.to_string_lossy().to_lowercase();
                    if ext_str == "fbx" || ext_str == "vrma" {
                        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                            out.push((stem.to_lowercase(), ext_str));
                        }
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

// ---------------------------------------------------------------------
//  辅助函数
// ---------------------------------------------------------------------

/// 模型名安全化（只允许字母数字下划线连字符）
pub fn sanitize_model_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}
