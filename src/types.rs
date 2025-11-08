//! 共享类型定义 - 避免循环依赖
//!
//! 这个模块包含游戏手柄相关的所有核心类型定义，
//! 被其他模块导入使用。

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// 游戏手柄按钮枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GamepadButton {
    A,
    B,
    X,
    Y,
    LeftShoulder,
    RightShoulder,
    Back,
    Start,
    LeftThumb,
    RightThumb,
    DPadUp,
    DPadDown,
    DPadLeft,
    DPadRight,
    LeftTrigger,
    RightTrigger,
}

/// 电量等级
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PowerLevel {
    Unknown,
    Empty,
    Low,
    Medium,
    Full,
}

/// 按键状态
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ButtonState {
    pub is_pressed: bool,
    pub value: f32, // 0.0-1.0 范围
}

/// 电量信息
#[derive(Debug, Clone)]
pub struct PowerInfo {
    pub level: PowerLevel,
    pub is_charging: bool,
}

/// 游戏手柄设备信息
#[derive(Debug, Clone)]
pub struct GamepadDeviceInfo {
    pub name: String,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub guid: String,
    pub power_info: PowerInfo,
}

/// 游戏手柄状态
#[derive(Debug, Clone)]
pub struct GamepadState {
    /// 模拟轴值
    pub axes: [f32; 4], // LeftX, LeftY, RightX, RightY
    /// 按键状态
    pub buttons: [ButtonState; 16], // 标准XInput按键
    /// 触发器
    pub triggers: [f32; 2], // Left, Right
    /// 时间戳
    pub timestamp: u64,
}

/// 历史数据点
#[derive(Debug, Clone)]
pub struct GamepadHistoryPoint {
    pub timestamp: u64,
    pub position: (f32, f32, f32, f32), // 左摇杆x, 左摇杆y, 右摇杆x, 右摇杆y
}

/// 性能统计
#[derive(Debug, Clone)]
pub struct PerformanceStats {
    pub polling_rate_avg: f32,
    pub polling_rate_min: f32,
    pub polling_rate_max: f32,
    pub avg_interval_us: f64,
    pub drop_rate: f32,
    pub avg_error_left: f32,
    pub avg_error_right: f32,
}

/// 方向分类统计
#[derive(Debug, Clone)]
pub struct DirectionBins {
    pub left_joystick: DirectionMap,
    pub right_joystick: DirectionMap,
}

/// 方向映射
pub type DirectionMap = Vec<(Direction, f32)>;

/// 方向表示
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Direction {
    pub angle: f32,     // 弧度，0.0-2π
    pub precision: u32, // 精度，决定分组粒度
}

/// 环形缓冲区
#[derive(Debug, Clone)]
pub struct RingBuffer<T> {
    buffer: VecDeque<T>,
    pub max_size: usize, // 使max_size字段为public
}

impl<T: Clone> RingBuffer<T> {
    pub fn new(max_size: usize) -> Self {
        Self {
            buffer: VecDeque::with_capacity(max_size),
            max_size,
        }
    }

    pub fn push(&mut self, item: T) {
        if self.buffer.len() >= self.max_size {
            self.buffer.pop_front();
        }
        self.buffer.push_back(item);
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
    }

    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn as_slice(&mut self) -> &[T] {
        self.buffer.make_contiguous()
    }
}

// Default trait implementations
impl Default for PowerInfo {
    fn default() -> Self {
        Self {
            level: PowerLevel::Unknown,
            is_charging: false,
        }
    }
}

impl Default for GamepadState {
    fn default() -> Self {
        Self {
            axes: [0.0; 4],
            buttons: std::array::from_fn(|_| ButtonState {
                is_pressed: false,
                value: 0.0,
            }),
            triggers: [0.0; 2],
            timestamp: 0,
        }
    }
}

impl Default for PerformanceStats {
    fn default() -> Self {
        Self {
            polling_rate_avg: 0.0,
            polling_rate_min: 0.0,
            polling_rate_max: 0.0,
            avg_interval_us: 0.0,
            drop_rate: 0.0,
            avg_error_left: 0.0,
            avg_error_right: 0.0,
        }
    }
}
