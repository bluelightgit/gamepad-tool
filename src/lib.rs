//! Slint Gamepad Tool
//!
//! A high-performance native gamepad testing tool built with Slint

// Core modules - 按正确的依赖顺序声明
mod types;
mod core;
mod gamepad;
mod gamepad_xinput;
mod ui;

// Re-export public types
pub use types::{
    GamepadButton, GamepadState, GamepadDeviceInfo, PowerInfo, PowerLevel, ButtonState,
    GamepadHistoryPoint, PerformanceStats, DirectionBins, Direction, RingBuffer
};
pub use core::{GamepadTool, AppConfig, PerformanceMetrics};
pub use gamepad::{GamepadManager, GamepadController};
pub use gamepad_xinput::XInputManager;
pub use ui::MainWindowController;

// Version info
pub const VERSION: &str = env!("CARGO_PKG_VERSION");