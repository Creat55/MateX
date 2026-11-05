// =====================================================================
//  taskbar/mod.rs
//  ---------------------------------------------------------------------
//  把"角色窗口"伪装成任务栏的一部分。
//
//  模块划分（三块）：
//    1. engine/      — D2D 渲染引擎（排版 + 渲染，纯图形层）
//    2. positioning/ — 风格选择（Icons/Tray 定位模式 + Win10/Win11 探测逻辑）
//    3. geometry.rs  — 尺寸与位置计算（坐标、DPI 缩放、窗口创建与重新定位）
//
//  依赖关系（单向，无循环）：
//    geometry.rs  →  positioning/  →  geometry.rs（仅 use ScaledParams/DpiScale/PositionMode）
//    engine/      独立，不依赖 positioning / geometry
//
//  外部 API（通过 taskbar:: 访问）全部在本文件 re-export，保持调用方无需改动。
// =====================================================================

pub mod engine;
pub mod geometry;
pub mod positioning;

// ---- （尺寸/位置/窗口管理）----
pub use geometry::{
    create_window_class, current_params, is_fullscreen_active, set_params, DpiScale, GeometryManager,
    PagingMetrics, PositionMode, ScaledParams, TaskbarParams,
};

// ---- （风格选择/探测）----
pub use positioning::{detect_initial_position_mode, invalidate_uia_cache};
