// build.rs — Tauri 构建脚本 + 兜底复制 Rust 插件到 resources/

use std::{fs, path::PathBuf};

fn main() {
    tauri_build::build();

    // 兜底复制 Rust 插件到 resources/（容错：插件未编译时跳过，不 panic）
    // 主要的复制流程由 scripts/copy-plugins.mjs 完成，这里只是避免
    // 在 IDE 单独跑 cargo check 时 resources/ 为空。
    let workspace = PathBuf::from("..");
    let target = if cfg!(debug_assertions) { workspace.join("target/debug") } else { workspace.join("target/release") };
    let out = PathBuf::from("resources");
    fs::create_dir_all(&out).ok();

    for name in &["nvml_plugin.dll", "sysinfo_plugin.dll", "music_player_plugin.dll", "weather_plugin.dll", "clipboard_plugin.dll", "email_monitor_plugin.dll"] {
        let src = target.join(name);
        if src.exists() {
            let _ = fs::copy(&src, out.join(name));
        }
    }
}
