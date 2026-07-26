use serde::{Serialize, Serializer};
use thiserror::Error;
use windows::core::Error as WinError;

// 1. 定义你自己的应用错误
// #[error("...")] 仅用于内部 Display/Debug 日志；发给前端的文案由 Serialize impl 用 t!() 翻译
#[derive(Debug, Error)]
pub enum AppError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Tauri error: {0}")]
    Tauri(#[from] tauri::Error),

    #[error("Windows API Error: {0}")]
    WinApi(#[from] WinError),

    #[error("Startup failed: {0}")]
    StartupFailed(String),

    #[error("Business logic error: {0}")]
    BusinessLogic(String),

    #[error("Plugin error: {0}")]
    PluginError(String),

    #[error("Plugin load error: {0}")]
    PluginLoadError(#[from] libloading::Error),
}

impl Serialize for AppError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // 发给前端的错误文案走 i18n（t! 宏），按错误类型映射到 error.* 翻译 key
        let msg = match self {
            AppError::Io(e) => crate::t!("error.io", e),
            AppError::Tauri(e) => crate::t!("error.tauri", e),
            AppError::WinApi(e) => crate::t!("error.windows_api", e),
            AppError::StartupFailed(s) => crate::t!("error.startup", s),
            AppError::BusinessLogic(s) => crate::t!("error.business", s),
            AppError::PluginError(s) => crate::t!("error.plugin", s),
            AppError::PluginLoadError(e) => crate::t!("error.plugin_load", e),
        };
        serializer.serialize_str(&msg)
    }
}
