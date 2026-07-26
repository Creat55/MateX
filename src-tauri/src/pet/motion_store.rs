// =====================================================================
//  pet/motion_store.rs
//  ---------------------------------------------------------------------
//  动作文件落盘 + model3.json 合并 + 模型 profile 分析。
//
//  存储布局：
//    appConfigDir/pet/<model_name>/
//      ├─ model3.json           ← 合并后的 model3.json（指向 resources 的 moc3/textures
//      │                          + 本地的 motion/builtin/* + motion/authored/*）
//      ├─ motion/
//      │   ├─ builtin/           ← 内置动作（首次启动从 resources 复制）
//      │   │   ├─ hiyori_happy.motion3.json
//      │   │   └─ ...
//      │   └─ authored/          ← AI 生成动作（用户可写）
//      │       └─ promptsoul_ai_<12hex>.motion3.json
//      └─ profile.json           ← 模型参数 profile（脱敏 catalog）
//
//  原始模型文件（.moc3, .png, .physics3.json 等）保留在 resources 只读目录，
//  通过 model3.json 的 FileReferences 引用。
// =====================================================================

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::pet::motion_defs;
use crate::pet::motion_doc::{MotionDocument, MotionManifestEntry};

/// AI 生成动作的最多数量（与 PromptSoul 上游一致）
pub const MAX_AUTHORED_MOTIONS: usize = 24;
/// 单模型最多总动作数（builtin + authored）
pub const MAX_TOTAL_MOTIONS: usize = 64;

/// 已生成的动作元信息（用于前端展示）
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
    pub mode: String, // "demo" | "provider"
    pub group: String,
    pub max_prompt_length: usize,
    pub builtin_motions: Vec<AuthoredMotionInfo>,
    pub authored_motions: Vec<AuthoredMotionInfo>,
}

/// 模型 profile 中的单个控制项（脱敏后的参数信息）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlProfile {
    pub token: String,        // c01, c02, ...（不透明 token）
    pub parameter_id: String, // 真实参数 ID（仅 host 知道）
    pub display_name: String, // 显示名（来自 cdi3.json）
    pub minimum: f32,
    pub maximum: f32,
    pub base: f32,
}

/// 模型 profile（脱敏 catalog）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelProfile {
    pub model_name: String,
    pub controls: Vec<ControlProfile>,
    pub revision: String,
}

/// 获取桌面伴侣数据目录（appConfigDir/pet/）
pub fn pet_data_dir(app: &AppHandle) -> PathBuf {
    let mut p = app.path().app_config_dir().unwrap_or_else(|_| PathBuf::from("."));
    p.push("pet");
    p
}

/// 获取指定模型的工作目录（appConfigDir/pet/<model>/）
pub fn model_work_dir(app: &AppHandle, model_name: &str) -> PathBuf {
    let mut p = pet_data_dir(app);
    p.push(sanitize_model_name(model_name));
    p
}

/// 确保模型工作目录存在，并初始化内置动作
pub fn ensure_model_workdir(app: &AppHandle, model_name: &str) -> io::Result<PathBuf> {
    let work = model_work_dir(app, model_name);
    fs::create_dir_all(work.join("motion").join("builtin"))?;
    fs::create_dir_all(work.join("motion").join("authored"))?;

    // 同步模型二进制资源（.moc3 / 纹理 / .physics3.json / .pose3.json / .cdi3.json）
    // 从 resources 只读目录复制到 appConfigDir 工作目录，使合并后的 model3.json
    // 能通过相对路径正确引用这些文件。
    sync_model_resources(app, model_name)?;

    // 迁移：为缺少 .meta.json 的旧动作创建占位名称，避免前端显示原始 motion_id
    migrate_authored_motion_meta(app, model_name);

    Ok(work)
}

/// 迁移旧动作的 meta.json
///
/// 旧版本 save_authored_motion 不写 .meta.json，导致 list_authored_motions
/// 回退到 motion_id 作为名称（前端显示为不可读的 ID）。
/// 此函数扫描 authored/ 目录，为每个缺少 .meta.json 的动作创建占位名称。
fn migrate_authored_motion_meta(app: &AppHandle, model_name: &str) {
    let work = model_work_dir(app, model_name);
    let authored_dir = work.join("motion").join("authored");
    let Ok(entries) = fs::read_dir(&authored_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(filename) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !filename.ends_with(".motion3.json") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let motion_id = stem.strip_suffix(".motion3").unwrap_or(stem).to_string();
        if !motion_id.starts_with("promptsoul_ai_") {
            continue;
        }
        // 已有 .meta.json 则跳过
        if read_motion_meta_name(app, model_name, &motion_id).is_some() {
            continue;
        }
        // 创建占位名称
        let placeholder = format!("AI {}", &motion_id["promptsoul_ai_".len()..]);
        let _ = write_motion_meta(app, model_name, &motion_id, &placeholder);
    }
}

/// 把 resources/pet/models/<model>/ 下的二进制资源复制到 appConfigDir 工作目录。
///
/// 只复制 .moc3 / .physics3.json / .pose3.json / .cdi3.json / 纹理目录，
/// 不复制 .model3.json（由 rebuild_merged_model3 生成合并版）和 motion/ 目录（由后端生成）。
///
/// 幂等：目标已存在且大小相同时跳过，避免每次启动都复制大纹理文件。
fn sync_model_resources(app: &AppHandle, model_name: &str) -> io::Result<()> {
    let src_dir = find_resource_model_dir(app, model_name)?;
    let dst_dir = model_work_dir(app, model_name);

    for entry in fs::read_dir(&src_dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };

        // 跳过 .model3.json（由 rebuild_merged_model3 生成）
        if name.ends_with(".model3.json") {
            continue;
        }
        // 跳过 .cmo3 / .can3（编辑器源文件，运行时不需要）
        if name.ends_with(".cmo3") || name.ends_with(".can3") {
            continue;
        }
        // 跳过 ReadMe.txt
        if name.eq_ignore_ascii_case("readme.txt") {
            continue;
        }
        // 跳过 motion 目录（由后端生成 builtin/authored）
        if path.is_dir() && name == "motion" {
            continue;
        }

        let dst_path = dst_dir.join(&name);
        if path.is_dir() {
            // 纹理目录（如 hiyori_pro_t11.2048/）：递归复制
            copy_dir_if_needed(&path, &dst_path)?;
        } else {
            // 单个文件：大小相同时跳过
            copy_file_if_needed(&path, &dst_path)?;
        }
    }
    Ok(())
}

/// 文件大小相同时跳过，避免不必要的磁盘写入
fn copy_file_if_needed(src: &Path, dst: &Path) -> io::Result<()> {
    if let (Ok(src_meta), Ok(dst_meta)) = (fs::metadata(src), fs::metadata(dst)) {
        if src_meta.len() == dst_meta.len() {
            return Ok(());
        }
    }
    fs::copy(src, dst)?;
    Ok(())
}

/// 递归复制目录（仅在文件大小不同时写入）
fn copy_dir_if_needed(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_if_needed(&path, &dst_path)?;
        } else {
            copy_file_if_needed(&path, &dst_path)?;
        }
    }
    Ok(())
}

/// 把内置动作写入工作目录（首次启动或动作定义更新时调用）
///
/// 流程：
///   1. 用 motion_defs::hiyori_motions() 构造 MotionDocument
///   2. 序列化为 .motion3.json 文件，写入 motion/builtin/
///   3. 重新生成合并的 model3.json
pub fn write_builtin_motions(app: &AppHandle, model_name: &str) -> io::Result<()> {
    let work = ensure_model_workdir(app, model_name)?;
    let builtin_dir = work.join("motion").join("builtin");

    let defs = motion_defs::hiyori_motions();
    for (motion_id, doc) in &defs.motions {
        let path = builtin_dir.join(format!("{}.motion3.json", motion_id));
        atomic_write_json(&path, doc)?;
    }

    // 重新生成合并的 model3.json
    rebuild_merged_model3(app, model_name)?;
    Ok(())
}

/// 重建合并后的 model3.json
///
/// 读取原始模型 model3.json（从 resources），把 FileReferences.Motions.PromptSoul[]
/// 替换为 builtin + authored 的合并列表。其他字段保持不变。
pub fn rebuild_merged_model3(app: &AppHandle, model_name: &str) -> io::Result<PathBuf> {
    let work = model_work_dir(app, model_name);
    let merged_path = work.join("model3.json");

    // 读取原始 model3.json（从 resources 目录）
    let original = read_original_model3(app, model_name)?;
    let mut doc: serde_json::Value = serde_json::from_str(&original)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid model3.json: {}", e)))?;

    // 收集所有动作的 manifest 条目
    let mut entries: Vec<MotionManifestEntry> = Vec::new();

    // builtin 动作
    let defs = motion_defs::hiyori_motions();
    for (motion_id, doc) in &defs.motions {
        let manifest_entry = defs
            .manifest
            .iter()
            .find(|(id, _, _, _)| id == motion_id)
            .cloned()
            .unwrap_or_else(|| (motion_id.clone(), motion_id.clone(), 0.5, 0.5));
        entries.push(manifest_entry);
        let _ = doc; // 文件已写入，这里只用 manifest
    }

    // authored 动作
    let authored = list_authored_motions(app, model_name)?;
    for a in &authored {
        entries.push((a.motion_id.clone(), a.name.clone(), a.fade_in, a.fade_out));
    }

    // 替换 FileReferences.Motions
    //
    // 每个动作独立一个组（组名 = motion_id），组内只有一个 motion 文件。
    // 这样前端可以用 live2dModel.motion(motion_id, 0, priority) 直接播放，
    // 不需要额外维护 motion_id → 组内索引 的映射。
    let file_refs = doc
        .get_mut("FileReferences")
        .and_then(|f| f.as_object_mut())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing FileReferences"))?;
    let motions = file_refs
        .entry("Motions")
        .or_insert_with(|| serde_json::json!({}));
    let motions_obj = motions
        .as_object_mut()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Motions must be object"))?;
    // 清空旧的动作组（保留原始 Idle/Flick/Tap 等？不，全部替换为我们的）
    motions_obj.clear();
    for (id, name, fade_in, fade_out) in &entries {
        let category = if id.starts_with("promptsoul_ai_") { "authored" } else { "builtin" };
        let entry = serde_json::json!({
            "File": format!("motion/{}/{}.motion3.json", category, id),
            "Name": name,
            "FadeInTime": fade_in,
            "FadeOutTime": fade_out,
        });
        motions_obj.insert(id.clone(), serde_json::Value::Array(vec![entry]));
    }

    atomic_write_json(&merged_path, &doc)?;
    Ok(merged_path)
}

/// 列出所有 AI 生成的动作
///
/// 文件命名规则：`<motion_id>.motion3.json`
/// 因此 file_stem = `<motion_id>.motion3`，需要去掉 `.motion3` 后缀得到真实 motion_id。
///
/// 动作名称从同名的 `.meta.json` 文件读取（save_authored_motion 写入），
/// 如果不存在则回退到 motion_id。
pub fn list_authored_motions(app: &AppHandle, model_name: &str) -> io::Result<Vec<AuthoredMotionInfo>> {
    let work = model_work_dir(app, model_name);
    let authored_dir = work.join("motion").join("authored");
    if !authored_dir.exists() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    for entry in fs::read_dir(&authored_dir)? {
        let entry = entry?;
        let path = entry.path();
        // 只处理 .motion3.json 文件（跳过 .meta.json）
        let filename = match path.file_name().and_then(|s| s.to_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };
        if !filename.ends_with(".motion3.json") {
            continue;
        }
        // file_stem 去掉 .json → "promptsoul_ai_xxx.motion3"
        // 再去掉 ".motion3" → 真实 motion_id "promptsoul_ai_xxx"
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let motion_id = stem.strip_suffix(".motion3").unwrap_or(stem).to_string();
        if !motion_id.starts_with("promptsoul_ai_") {
            continue;
        }
        // 读取 motion3.json 提取 duration
        let content = fs::read_to_string(&path)?;
        let doc: MotionDocument = match serde_json::from_str(&content) {
            Ok(d) => d,
            Err(_) => continue, // 跳过损坏文件
        };
        // 从 .meta.json 读取动作名
        let name = read_motion_meta_name(app, model_name, &motion_id).unwrap_or_else(|| motion_id.clone());
        out.push(AuthoredMotionInfo {
            motion_id,
            name,
            file: filename,
            duration: doc.Meta.Duration,
            fade_in: 0.5,
            fade_out: 0.5,
        });
    }
    // 按动作名排序，保证列表稳定
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// 读取动作的 meta.json（保存动作名等元信息）
fn read_motion_meta_name(app: &AppHandle, model_name: &str, motion_id: &str) -> Option<String> {
    let meta_path = model_work_dir(app, model_name)
        .join("motion")
        .join("authored")
        .join(format!("{}.meta.json", motion_id));
    let content = fs::read_to_string(&meta_path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&content).ok()?;
    v.get("name").and_then(|n| n.as_str()).map(|s| s.to_string())
}

/// 写入动作的 meta.json（保存动作名等元信息）
fn write_motion_meta(app: &AppHandle, model_name: &str, motion_id: &str, name: &str) -> io::Result<()> {
    let meta_path = model_work_dir(app, model_name)
        .join("motion")
        .join("authored")
        .join(format!("{}.meta.json", motion_id));
    let meta = serde_json::json!({ "name": name });
    atomic_write_json(&meta_path, &meta)
}

/// 列出所有 builtin 动作（从 motion_defs 直接读，不读盘）
pub fn list_builtin_motions() -> Vec<AuthoredMotionInfo> {
    motion_defs::hiyori_motions()
        .manifest
        .iter()
        .map(|(id, name, fade_in, fade_out)| AuthoredMotionInfo {
            motion_id: id.clone(),
            name: name.clone(),
            file: format!("{}.motion3.json", id),
            duration: 0.0, // 由 motion_defs 内部决定，这里不重复算
            fade_in: *fade_in,
            fade_out: *fade_out,
        })
        .collect()
}

/// 删除 AI 生成的动作
pub fn delete_authored_motion(app: &AppHandle, model_name: &str, motion_id: &str) -> io::Result<()> {
    if !motion_id.starts_with("promptsoul_ai_") {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not an authored motion"));
    }
    let work = model_work_dir(app, model_name);
    let path = work.join("motion").join("authored").join(format!("{}.motion3.json", motion_id));
    if path.exists() {
        fs::remove_file(&path)?;
    }
    rebuild_merged_model3(app, model_name)?;
    Ok(())
}

/// 保存 AI 生成的动作（编译后落盘 + 重建 model3.json）
pub fn save_authored_motion(
    app: &AppHandle,
    model_name: &str,
    motion_id: &str,
    name: &str,
    doc: &MotionDocument,
) -> io::Result<()> {
    if !motion_id.starts_with("promptsoul_ai_") {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "authored motion id must start with promptsoul_ai_"));
    }
    let work = ensure_model_workdir(app, model_name)?;
    let path = work.join("motion").join("authored").join(format!("{}.motion3.json", motion_id));

    // 检查数量上限
    let existing = list_authored_motions(app, model_name)?;
    let replacing = existing.iter().any(|m| m.motion_id == motion_id);
    if !replacing && existing.len() >= MAX_AUTHORED_MOTIONS {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("max {} authored motions reached", MAX_AUTHORED_MOTIONS),
        ));
    }

    atomic_write_json(&path, doc)?;
    // 保存动作名到 .meta.json（list_authored_motions 读取）
    write_motion_meta(app, model_name, motion_id, name)?;
    rebuild_merged_model3(app, model_name)?;
    Ok(())
}

/// 获取合并后的 model3.json 路径（前端通过 convertFileSrc 加载）
pub fn merged_model3_path(app: &AppHandle, model_name: &str) -> PathBuf {
    model_work_dir(app, model_name).join("model3.json")
}

/// 读取原始 model3.json（从 resources/pet/models/<model>/）
fn read_original_model3(app: &AppHandle, model_name: &str) -> io::Result<String> {
    let resource_path = find_resource_model3(app, model_name)?;
    fs::read_to_string(resource_path)
}

/// 在 resources 目录中查找模型的 .model3.json
///
/// 查找顺序：
///   1. resources/pet/models/<model>/<model>.model3.json
///   2. resources/pet/models/<model>/index.model3.json
///   3. resources/pet/models/<model>/ 下任意 .model3.json
pub fn find_resource_model3(app: &AppHandle, model_name: &str) -> io::Result<PathBuf> {
    let model_dir = find_resource_model_dir(app, model_name)?;
    // 优先 <model>.model3.json
    let preferred = model_dir.join(format!("{}.model3.json", sanitize_model_name(model_name)));
    if preferred.exists() {
        return Ok(preferred);
    }
    // 兜底：取目录下第一个 .model3.json
    for entry in fs::read_dir(&model_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if stem.ends_with(".model3") {
                    return Ok(path);
                }
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, format!("no .model3.json in {}", model_dir.display())))
}

/// 查找 models 根目录（resources/pet/models/）。
///
/// 与 i18n::find_lang_dir 一致的多路径搜索：
///   1. Tauri resource_dir() / pet / models
///   2. exe 向上回溯最多 5 级（dev: target/debug → target → src-tauri → 项目根 → ...），
///      每级检查 <dir>/src-tauri/resources/pet/models 和 <dir>/resources/pet/models
///   3. cwd / src-tauri / resources / pet / models 和 cwd / resources / pet / models
///
/// dev 模式下 resource_dir() 返回 target/debug/（不含 resources），
/// 必须用 exe ancestors 才能找到 src-tauri/resources/pet/models/。
pub fn find_models_root(app: &AppHandle) -> io::Result<PathBuf> {
    // 1. 优先从源码目录查找（dev 模式下 resource_dir 指向 target/debug/，
    //    Tauri 不会自动同步新增的 .vrm 文件到 target/debug/resources/，
    //    所以 dev 模式下必须优先读源码目录 src-tauri/resources/pet/models）
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let mut current = exe_dir;
            for _ in 0..6 {
                // 检查 <current>/src-tauri/resources/pet/models
                let p1 = current.join("src-tauri").join("resources").join("pet").join("models");
                if p1.is_dir() {
                    return Ok(p1);
                }
                // 检查 <current>/resources/pet/models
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

    // 2. cwd 相对路径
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

    // 3. 最后回退到 Tauri resource_dir（build 产物路径）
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

/// 查找 animations 根目录（resources/pet/animations/）。
///
/// 搜索策略与 find_models_root 一致，只是把 "models" 换成 "animations"。
/// 用于存放 Mixamo .fbx / .vrma 等动画资源。
pub fn find_animations_root(app: &AppHandle) -> io::Result<PathBuf> {
    // 1. 优先从源码目录查找（与 find_models_root 同理，dev 模式下避免读 target/debug/）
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

    // 2. cwd 相对路径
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

    // 3. 最后回退到 Tauri resource_dir（build 产物路径）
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
/// 找不到返回 NotFound 错误。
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
    // 2. 大小写不敏感匹配：遍历目录，找 stem 忽略大小写等于 name 的文件
    let target_lower = safe_name.to_lowercase();
    if let Ok(entries) = fs::read_dir(&anim_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext_ok = path.extension()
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
/// 返回小写名以与前端 motion_id（小写）对齐，
/// 避免 "Happy.fbx" 与 motion_id "happy" 不匹配。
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
                            // 统一转小写，与前端 motion_id 对齐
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

/// 判断指定模型是否为 VRM 单文件格式（而非 Live2D 目录格式）。
/// VRM 模型跳过 model3.json 合并 / moc3 同步 / builtin motion3.json 写入等 Live2D 专属流程。
pub fn is_vrm_model(app: &AppHandle, model_name: &str) -> bool {
    let Ok(models_root) = find_models_root(app) else {
        return false;
    };
    models_root.join(format!("{}.vrm", sanitize_model_name(model_name))).exists()
}

/// 把 motion_name 解析为 (category, motion_id)。
///
/// category = "builtin" 或 "authored"
pub fn resolve_motion_category(motion_name: &str) -> (&'static str, String) {
    if motion_name.starts_with("promptsoul_ai_") {
        return ("authored", motion_name.to_string());
    }
    // emotion 别名 → builtin motion_id
    if let Some(id) = motion_defs::emotion_to_motion_id(motion_name) {
        return ("builtin", id.to_string());
    }
    // 直接传 motionId
    ("builtin", motion_name.to_string())
}

/// 模型名安全化（只允许字母数字下划线连字符）
fn sanitize_model_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

/// 原子写 JSON 文件（先写临时文件再 rename，避免半写入状态）
pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let content = serde_json::to_string_pretty(value)?;
    let content = format!("{}\n", content);
    atomic_write_bytes(path, content.as_bytes())
}

/// 原子写字节（先写 .tmp.<pid> 再 rename）
pub fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// 生成新的 authored motion ID
///
/// 格式：`promptsoul_ai_<slug>_<4hex>`
/// - slug 来自动作名（中文转拼音首字母 / 英文小写），最多 16 字符
/// - 4hex 后缀避免同名冲突
///
/// 示例：「开心挥手」→ promptsoul_ai_kaixinhuishou_a1b2
///       「Wave Hand」→ promptsoul_ai_wavehand_a1b2
pub fn generate_authored_motion_id(name: &str) -> String {
    use rand::Rng;
    let slug = slugify_motion_name(name);
    let suffix: u16 = rand::thread_rng().gen();
    format!("promptsoul_ai_{}_{:x}", slug, suffix)
}

/// 把动作名转为 motion_id 兼容的 slug（小写字母+数字，下划线分隔）
fn slugify_motion_name(name: &str) -> String {
    let name = name.trim().to_lowercase();
    // 纯 ASCII 字母数字：直接保留
    let ascii: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-' || *c == ' ')
        .map(|c| if c == ' ' || c == '-' { '_' } else { c })
        .collect();
    if !ascii.is_empty() {
        return ascii.chars().take(16).collect();
    }
    // 非纯 ASCII（中文等）：用字节哈希生成短 slug
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    let hash = hasher.finish();
    format!("m{:x}", hash & 0xFFFF)
}

/// 读取模型 profile（用于 AI 动作生成的脱敏 catalog）
///
/// 简化版：直接从 .cdi3.json 读取参数列表，不分析 safeRanges / basePose
/// （这些可以从已有动作动态观察，但实现复杂，留待后续）。
pub fn load_model_profile(app: &AppHandle, model_name: &str) -> io::Result<ModelProfile> {
    let model_dir = find_resource_model_dir(app, model_name)?;

    // 查找 .cdi3.json
    let mut cdi_path: Option<PathBuf> = None;
    for entry in fs::read_dir(&model_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if stem.ends_with(".cdi3") {
                    cdi_path = Some(path);
                    break;
                }
            }
        }
    }

    let controls = if let Some(cdi_path) = cdi_path {
        let content = fs::read_to_string(&cdi_path)?;
        let doc: serde_json::Value = serde_json::from_str(&content)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        parse_cdi_parameters(&doc)
    } else {
        Vec::new()
    };

    // revision：基于 controls 数量和模型名生成稳定哈希
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(model_name.as_bytes());
    for c in &controls {
        hasher.update(c.parameter_id.as_bytes());
    }
    let digest = hasher.finalize();
    let revision: String = digest[..8].iter().map(|b| format!("{:02x}", b)).collect();

    Ok(ModelProfile {
        model_name: model_name.to_string(),
        controls,
        revision,
    })
}

/// 从 .cdi3.json 解析参数列表
///
/// 注意：.cdi3.json 只包含 Id/Name/Group，**不含** Min/Max/DefaultValue。
/// 参数的真实范围在 .moc3 二进制中，无法直接解析。
/// 因此这里用 `hiyori_parameter_ranges()` 提供的硬编码范围表补充。
/// 对于未在表中的参数，回退到通用范围 [-1, 1, base=0]。
fn parse_cdi_parameters(doc: &serde_json::Value) -> Vec<ControlProfile> {
    let params = doc
        .get("Parameters")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();

    let mut controls = Vec::new();
    for (i, param) in params.iter().enumerate() {
        let id = param.get("Id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if id.is_empty() {
            continue;
        }
        let display_name = param
            .get("DisplayName")
            .and_then(|v| v.as_str())
            .unwrap_or(&id)
            .to_string();
        // 从 Hiyori 参数范围表查找真实范围
        let (minimum, maximum, base) = hiyori_parameter_ranges()
            .iter()
            .find(|(pid, _, _, _)| pid == &id)
            .map(|(_, min, max, b)| (*min, *max, *b))
            .unwrap_or((-1.0, 1.0, 0.0));
        // token: c01, c02, ...（不透明，AI 不知道真实 ID）
        let token = format!("c{:02}", i + 1);
        controls.push(ControlProfile {
            token,
            parameter_id: id,
            display_name,
            minimum,
            maximum,
            base,
        });
    }
    controls
}

/// Hiyori 模型参数范围表 (param_id, min, max, default)
///
/// 数据来源：Live2D Cubism 官方 Hiyori 模型参数定义。
/// 这些范围决定了归一化值 [-1, 1] 到真实参数值的映射：
///   v >= 0 → base + v * (max - base)
///   v < 0  → base + (-v) * (min - base)
fn hiyori_parameter_ranges() -> &'static [(&'static str, f32, f32, f32)] {
    &[
        // 头部角度
        ("ParamAngleX", -30.0, 30.0, 0.0),
        ("ParamAngleY", -30.0, 30.0, 0.0),
        ("ParamAngleZ", -30.0, 30.0, 0.0),
        ("ParamEyeLOpen", 0.0, 1.0, 1.0),
        ("ParamEyeROpen", 0.0, 1.0, 1.0),
        ("ParamEyeLSmile", 0.0, 1.0, 0.0),
        ("ParamEyeRSmile", 0.0, 1.0, 0.0),
        ("ParamEyeBallX", -1.0, 1.0, 0.0),
        ("ParamEyeBallY", -1.0, 1.0, 0.0),
        ("ParamBrowLY", -1.0, 1.0, 0.0),
        ("ParamBrowRY", -1.0, 1.0, 0.0),
        ("ParamBrowLX", -1.0, 1.0, 0.0),
        ("ParamBrowRX", -1.0, 1.0, 0.0),
        ("ParamMouthForm", -1.0, 1.0, 0.0),
        ("ParamMouthOpenY", 0.0, 1.0, 0.0),
        // 身体
        ("ParamBodyAngleX", -10.0, 10.0, 0.0),
        ("ParamBodyAngleY", -10.0, 10.0, 0.0),
        ("ParamBodyAngleZ", -10.0, 10.0, 0.0),
        ("ParamBreath", 0.0, 1.0, 0.0),
        // 手臂
        ("ParamArmLA", 0.0, 1.0, 0.0),
        ("ParamArmRA", 0.0, 1.0, 0.0),
        ("ParamArmLB", 0.0, 1.0, 0.0),
        ("ParamArmRB", 0.0, 1.0, 0.0),
        ("ParamHandL", 0.0, 1.0, 0.0),
        ("ParamHandR", 0.0, 1.0, 0.0),
        // 其他
        ("ParamHairFront", 0.0, 1.0, 0.0),
        ("ParamHairSide", 0.0, 1.0, 0.0),
        ("ParamHairBack", 0.0, 1.0, 0.0),
        ("ParamHairAhoge", -10.0, 10.0, 0.0),
        ("ParamShoulder", 0.0, 1.0, 0.0),
        ("ParamBustX", -1.0, 1.0, 0.0),
        ("ParamBustY", -1.0, 1.0, 0.0),
        ("ParamCheek", 0.0, 1.0, 0.0),
    ]
}
