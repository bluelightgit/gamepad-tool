//! Slint Gamepad Tool
//!
//! A high-performance native gamepad testing tool built with Slint

// Core modules - 按正确的依赖顺序声明
mod core;
mod gamepad;
mod gamepad_xinput;
mod types;
mod ui;

// Re-export public types
pub use core::{AppConfig, GamepadTool, PerformanceMetrics};
pub use gamepad::{GamepadController, GamepadManager};
pub use gamepad_xinput::XInputManager;
pub use types::{
    ButtonState, Direction, DirectionBins, GamepadButton, GamepadDeviceInfo, GamepadHistoryPoint,
    GamepadState, PerformanceStats, PowerInfo, PowerLevel, RingBuffer,
};
pub use ui::MainWindowController;

// Version info
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
