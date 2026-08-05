//! Gamepad Tool
//!
//! A high-performance native gamepad testing tool built with Slint

// Core modules - 按正确的依赖顺序声明
pub mod backend;
mod core;
mod device_metadata;
mod game_input;
pub mod gamepad;
mod raw_input;
mod stats;
pub mod types;
pub mod ui;

// Re-export public types
pub use backend::{create_backend, BackendKind, InputBackend};
pub use core::{GamepadTool, PerformanceMetrics};
pub use gamepad::{DeviceEntry, GamepadManager};
pub use stats::{
    AnalyzerStats, DirectionBins, GamepadAnalyzer, IntervalStats, PollingStats, RadiusStats,
};
pub use types::{
    Axis, BackendEvent, ButtonIdx, ButtonState, DeviceDescriptor, DeviceId, GamepadHistoryPoint,
    InputSnapshot, PowerInfo, PowerLevel,
};

// Version info
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// 应用配置（供二进制使用）
pub use core::AppConfig;
