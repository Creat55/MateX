// build.rs — Tauri 构建脚本：同步 lang 资源 + IDE 兜底复制插件 DLL
//
// 职责边界（读改前务必看这里）：
//   1) lang/ → resources/lang/ 同步（唯一实现）。
//   2) IDE 里单独跑 `cargo check` 时，如果 resources/ 里一个插件 DLL 都没有，
//      按 scripts/plugins.mjs 生成的 resources/plugins.json 清单做一次「兜底复制」。
//
// 这里不做校验、也不覆盖已有产物：
//   - 插件集合的唯一事实源是 cargo metadata（见 scripts/plugins.mjs），
//     build.rs 只消费它产出的清单文件，不维护任何插件白名单。
//   - 「复制 + 校验 + 写清单」由 `pnpm build`（prebuild → node scripts/plugins.mjs build release）
//     负责。若 build.rs 无条件复制，`cargo check`（debug）就会用 debug DLL 覆盖上一次
//     release 打包产物。因此只在 resources/ 完全没有清单 DLL 时兜底，且只补缺、不覆盖。
//   - 校验失败必须让构建失败，那是 scripts/plugins.mjs 的职责，不在这里做。

use std::{
    env, fs,
    path::{Path, PathBuf},
};

const MANIFEST_FILE: &str = "plugins.json";

fn main() {
    // lang 目录变化时重新运行 build.rs（否则增量编译不会重新复制 lang）
    println!("cargo:rerun-if-changed=../lang");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR 未设置"));
    let out = manifest_dir.join("resources");
    fs::create_dir_all(&out).ok();

    println!("cargo:rerun-if-changed={}", out.join(MANIFEST_FILE).display());
    fallback_copy_plugins(&out);
    sync_lang(&manifest_dir, &out);

    // 最后调用 tauri_build（会验证 tauri.conf.json 的 resources glob）
    tauri_build::build();
}

/// 插件 DLL 的「兜底复制」：只在 resources/ 一个清单 DLL 都没有时执行。
///
/// 数据来源：`resources/plugins.json`（scripts/plugins.mjs 产出，随包一起分发）。
/// 没有清单（老工作区 / 刚克隆还没打包过）时什么都不做——`cargo check` 仍然可以过。
fn fallback_copy_plugins(out: &Path) {
    let manifest_path = out.join(MANIFEST_FILE);
    let Ok(text) = fs::read_to_string(&manifest_path) else {
        println!(
            "cargo:warning=未找到插件清单 resources/{MANIFEST_FILE}，跳过插件兜底复制（打包时由 scripts/plugins.mjs 生成）"
        );
        return;
    };

    let files: Vec<String> = serde_json::from_str::<serde_json::Value>(&text).ok().map_or_else(Vec::new, |manifest| {
        manifest
            .get("plugins")
            .and_then(|plugins| plugins.as_array())
            .map(|plugins| plugins.iter().filter_map(|p| p.get("file").and_then(|f| f.as_str()).map(str::to_string)).collect())
            .unwrap_or_default()
    });
    if files.is_empty() {
        println!("cargo:warning=插件清单为空，跳过插件兜底复制");
        return;
    }

    // 只要清单里已有一个 DLL 落在 resources/，就认为本轮产物已由 scripts/plugins.mjs 同步过。
    // 直接跳过，避免 cargo check（debug）把 debug DLL 盖到上一次 release 打包产物上。
    if files.iter().any(|file| out.join(file).exists()) {
        println!("cargo:warning=resources/ 已包含插件 DLL，跳过兜底复制（同步与校验由 scripts/plugins.mjs 负责）");
        return;
    }

    let Some(profile_dir) = target_profile_dir() else {
        println!("cargo:warning=无法从 OUT_DIR 推导 target profile 目录，跳过插件兜底复制");
        return;
    };

    for file in &files {
        let src = profile_dir.join(file);
        // 插件 DLL 重编译后必须重跑 build.rs，否则 resources/ 里可能残留旧 ABI 的 DLL。
        println!("cargo:rerun-if-changed={}", src.display());
        if !src.exists() {
            println!("cargo:warning=兜底复制跳过 {}：产物不存在，请先运行 node scripts/plugins.mjs build <profile>", src.display());
            continue;
        }
        match fs::copy(&src, out.join(file)) {
            Ok(_) => eprintln!("[build] 兜底复制插件 DLL（仅供 IDE 使用）：{file}"),
            Err(e) => println!("cargo:warning=兜底复制 {file} 失败：{e}"),
        }
    }
}

/// 从 OUT_DIR 推导 `<target>/<profile>` 目录。
///
/// OUT_DIR 形如 `<target>/<profile>/build/<crate>-<hash>/out`，上溯 3 级即得
/// `<target>/<profile>`。这样不假设 target 在仓库根，也自动服从 CARGO_TARGET_DIR。
fn target_profile_dir() -> Option<PathBuf> {
    let out_dir = env::var_os("OUT_DIR")?;
    PathBuf::from(out_dir).ancestors().nth(3).map(Path::to_path_buf)
}

/// 复制 lang/ 目录到 resources/lang/（多语言 JSON 文件）
///
/// 必须在 tauri_build::build() 之前完成，否则 tauri_build 验证 resources glob 时
/// 会因 resources/lang/ 不存在而报错。先清理旧目录，避免删除 locale 后残留。
fn sync_lang(manifest_dir: &Path, out: &Path) {
    let lang_src = manifest_dir.join("..").join("lang");
    let lang_dst = out.join("lang");
    if !lang_src.is_dir() {
        return;
    }
    fs::remove_dir_all(&lang_dst).ok();
    copy_dir_recursive(&lang_src, &lang_dst);
}

/// 递归复制目录（覆盖已存在文件，忽略错误以容错）
fn copy_dir_recursive(src: &PathBuf, dst: &PathBuf) {
    if let Err(e) = fs::create_dir_all(dst) {
        eprintln!("[build] 创建目录失败 {}: {}", dst.display(), e);
        return;
    }
    let Ok(entries) = fs::read_dir(src) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let dest_path = dst.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_dir_recursive(&path, &dest_path);
        } else {
            let _ = fs::copy(&path, &dest_path);
        }
    }
}
