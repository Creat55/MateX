// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("Application panicked: {}\nBacktrace:\n{:?}", info, std::backtrace::Backtrace::capture());
        eprintln!("{}", msg);
        if let Ok(mut path) = std::env::current_exe() {
            path.pop();
            path.push("crash.log");
            let _ = std::fs::write(path, msg);
        }
    }));
    mateinfinity_lib::run()
}
