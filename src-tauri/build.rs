// fn main() {
//     tauri_build::build()
// }
use std::{fs, path::PathBuf};

fn main() {
    tauri_build::build();

    let workspace = PathBuf::from("..");

    let target = if cfg!(debug_assertions) { workspace.join("target/debug") } else { workspace.join("target/release") };

    let out = PathBuf::from("resources");

    fs::create_dir_all(&out).unwrap();

    fs::copy(target.join("nvml_plugin.dll"), out.join("nvml_plugin.dll")).unwrap();

    fs::copy(target.join("sysinfo_plugin.dll"), out.join("sysinfo_plugin.dll")).unwrap();
}
