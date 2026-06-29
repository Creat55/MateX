use serde::{Serialize, Serializer};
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

    #[error("载入插件错误：{0}")]
    PluginLoadError(#[from] libloading::Error),
}
impl Serialize for AppError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // 这一步就是把上面 #[error("...")] 里的文字，变成普通字符串发给前端
        serializer.serialize_str(&self.to_string())
    }
}
