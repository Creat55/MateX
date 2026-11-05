// build.rs — Tauri 构建脚本 + 兜底复制 Rust 插件和 lang 目录到 resources/

use std::{fs, path::PathBuf};

fn main() {
    // lang 目录变化时重新运行 build.rs（否则增量编译不会重新复制 lang）
    println!("cargo:rerun-if-changed=../lang");

    let workspace = PathBuf::from("..");
    let target = if cfg!(debug_assertions) { workspace.join("target/debug") } else { workspace.join("target/release") };
    let out = PathBuf::from("resources");
    fs::create_dir_all(&out).ok();

    // 兜底复制 Rust 插件到 resources/（容错：插件未编译时跳过，不 panic）
    // 主要的复制流程由 scripts/copy-plugins.mjs 完成，这里只是避免
    // 在 IDE 单独跑 cargo check 时 resources/ 为空。
    for name in &[
        "nvml_plugin.dll",
        "sysinfo_plugin.dll",
        "amdgpu_plugin.dll",
        "email_monitor_plugin.dll",
        "music_player_plugin.dll",
        "weather_plugin.dll",
        "clipboard_plugin.dll",
        "mic_camera_monitor.dll",
        "smzdm_plugin.dll",
    ] {
        let src = target.join(name);
        // 插件 DLL 重编译后必须重跑 build.rs，否则 resources/ 里可能残留旧 ABI 的 DLL。
        println!("cargo:rerun-if-changed={}", src.display());
        if src.exists() {
            let _ = fs::copy(&src, out.join(name));
        }
    }

    // 复制 lang/ 目录到 resources/lang/（多语言 JSON 文件）
    // 必须在 tauri_build::build() 之前完成，否则 tauri_build 验证 resources glob 时
    // 会因 resources/lang/ 不存在而报错。
    // 先清理旧目录，避免删除 locale 后残留。
    let lang_src = workspace.join("lang");
    let lang_dst = out.join("lang");
    if lang_src.is_dir() {
        let _ = fs::remove_dir_all(&lang_dst);
        copy_dir_recursive(&lang_src, &lang_dst);
    }

    // 最后调用 tauri_build（会验证 tauri.conf.json 的 resources glob）
    tauri_build::build();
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
