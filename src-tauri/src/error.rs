use thiserror::Error;
use windows::core::Error as WinError;

// 1. 定义你自己的应用错误
#[derive(Debug, Error)]
pub enum AppError {
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error), // 自动将 std::io::Error 转换过来

    #[error("Tauri 内部错误: {0}")]
    Tauri(#[from] tauri::Error), // 自动将 tauri::Error 转换过来

    #[error("Windows API Error: {0}")]
    WinApi(#[from] WinError), // 自动实现 From<WinError>

    #[error("启动错误：{0}")]
    StartupFailed(String),

    #[error("业务逻辑错误: {0}")]
    BusinessLogic(String),

    #[error("插件错误：{0}")]
    PluginError(String),

    #[error("载入插件错误：{}")]
    PluginLoadError(#[from] libloading::Error),
}
