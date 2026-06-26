use thiserror::Error;
use windows::core::Error as WinError;

#[derive(Error, Debug)]
pub enum AppError {
    #[error("startup failed")]
    StartupFailed { context: String },

    #[error("plugin error")]
    PluginError { context: String, plugin_name: Option<String> },

    #[error("Windows API Error: {0}")]
    WinApi(#[from] WinError), // 自动实现 From<WinError>
}
