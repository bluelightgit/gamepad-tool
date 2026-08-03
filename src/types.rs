//! 共享类型定义 - 避免循环依赖
//!
//! 这个模块包含游戏手柄相关的所有核心类型定义，
//! 被其他模块导入使用。

use serde::{Deserialize, Serialize};

/// 设备 ID（后端分配，保持稳定，重连复用）
pub type DeviceId = u32;

/// 模拟轴索引（与 GamepadState.axes 数组对应）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Axis {
    LeftX = 0,
    LeftY = 1,
    RightX = 2,
    RightY = 3,
}

impl Axis {
    pub fn index(self) -> usize {
        self as usize
    }
}

/// 按钮逻辑索引（标准手柄布局，由后端映射统一）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ButtonIdx {
    A = 0,
    B = 1,
    X = 2,
    Y = 3,
    LeftShoulder = 4,
    RightShoulder = 5,
    Back = 6,
    Start = 7,
    LeftThumb = 8,
    RightThumb = 9,
    DPadUp = 10,
    DPadDown = 11,
    DPadLeft = 12,
    DPadRight = 13,
    LeftTrigger = 14,
    RightTrigger = 15,
}

impl ButtonIdx {
    pub fn index(self) -> usize {
        self as usize
    }

    /// 从索引还原（0..16 之外回退到 A）
    pub fn from_index(index: usize) -> Self {
        match index {
            0 => Self::A,
            1 => Self::B,
            2 => Self::X,
            3 => Self::Y,
            4 => Self::LeftShoulder,
            5 => Self::RightShoulder,
            6 => Self::Back,
            7 => Self::Start,
            8 => Self::LeftThumb,
            9 => Self::RightThumb,
            10 => Self::DPadUp,
            11 => Self::DPadDown,
            12 => Self::DPadLeft,
            13 => Self::DPadRight,
            14 => Self::LeftTrigger,
            _ => Self::RightTrigger,
        }
    }
}

/// 后端事件（统一事件模型：静止时无事件）
#[derive(Debug, Clone)]
pub enum BackendEvent {
    /// 设备接入（含描述信息）
    Connected(DeviceDescriptor),
    /// 设备拔出
    Disconnected(DeviceId),
    /// 电量或供电状态变化
    PowerChanged { device: DeviceId, power: PowerInfo },
    /// 轴变化（值 -1.0..=1.0，原始数据无死区裁剪）
    AxisChanged {
        device: DeviceId,
        axis: Axis,
        value: f32,
    },
    /// 按钮/扳机变化（pressed 为按下状态；value 0.0..=1.0，扳机为模拟量）
    ButtonChanged {
        device: DeviceId,
        button: ButtonIdx,
        pressed: bool,
        value: f32,
    },
}

/// 设备描述（连接时携带）
#[derive(Debug, Clone)]
pub struct DeviceDescriptor {
    pub id: DeviceId,
    pub name: String,
    /// 物理设备 VID/PID；可解析时优先于兼容接口身份。
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    /// WGI/HID/XInput 兼容接口暴露的 VID/PID，可能与物理设备不同。
    pub interface_vendor_id: Option<u16>,
    pub interface_product_id: Option<u16>,
    pub guid: String,
    /// 是否为标准 Gamepad 布局（false 表示走 SDL 映射）
    pub is_standard: bool,
    pub power: PowerInfo,
}

/// 最新快照（UI 只读，采集线程写入）
#[derive(Debug, Clone)]
pub struct InputSnapshot {
    pub axes: [f32; 4], // LeftX, LeftY, RightX, RightY (-1..=1)
    pub buttons: [ButtonState; 16],
    pub triggers: [f32; 2], // Left, Right (0..=1)
    /// 后端报告的原始包序号（XInput dwPacketNumber / gilrs 事件计数）
    pub packet_count: u64,
    /// 最近一次事件时间（单调时钟）
    pub last_event: std::time::Instant,
}

impl Default for InputSnapshot {
    fn default() -> Self {
        Self {
            axes: [0.0; 4],
            buttons: std::array::from_fn(|_| ButtonState {
                is_pressed: false,
                value: 0.0,
            }),
            triggers: [0.0; 2],
            packet_count: 0,
            last_event: std::time::Instant::now(),
        }
    }
}

/// 电量等级
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PowerLevel {
    Unknown,
    Empty,
    Low,
    Medium,
    Full,
}

impl PowerLevel {
    /// 将真实百分比映射到 XInput 兼容的四档区间。
    pub fn from_percent(percent: u8) -> Self {
        match percent.min(100) {
            0..=10 => Self::Empty,
            11..=39 => Self::Low,
            40..=69 => Self::Medium,
            _ => Self::Full,
        }
    }

    /// 四档电量在进度条中的示意位置；文本仍显示原始档位而非百分比。
    pub fn bar_percent(self) -> i32 {
        match self {
            Self::Full => 100,
            Self::Medium => 70,
            Self::Low => 40,
            Self::Empty => 10,
            Self::Unknown => -1,
        }
    }
}

/// 按键状态
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ButtonState {
    pub is_pressed: bool,
    pub value: f32, // 0.0-1.0 范围
}

/// 电量信息
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowerInfo {
    /// 设备/驱动提供的真实百分比；None 表示只有档位或无法读取。
    pub percent: Option<u8>,
    pub level: PowerLevel,
    pub is_charging: bool,
    /// 连接方式：true=无线，false=有线（未知时视为有线）
    pub wireless: bool,
}

/// 震动能力（按设备/后端；UI 据此决定显示哪些马达滑杆）
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VibrationCapability {
    /// 后端+设备是否支持震动
    pub supported: bool,
    /// 左马达（低频）
    pub left_motor: bool,
    /// 右马达（高频）
    pub right_motor: bool,
    /// 扳机马达（LT/RT 震动，WGI Xbox 系才有）
    pub trigger_motors: bool,
    /// 能力说明（UI 提示用）
    pub description: &'static str,
}

impl VibrationCapability {
    pub const fn unsupported() -> Self {
        Self {
            supported: false,
            left_motor: false,
            right_motor: false,
            trigger_motors: false,
            description: "当前设备/后端不支持震动",
        }
    }
}

/// 历史数据点（单摇杆：左/右各自独立轨迹，互不共享容量与采样）
#[derive(Debug, Clone)]
pub struct GamepadHistoryPoint {
    pub timestamp: u64,
    pub position: (f32, f32), // 该摇杆的 x, y
}

// Default trait implementations
impl Default for PowerInfo {
    fn default() -> Self {
        Self {
            percent: None,
            level: PowerLevel::Unknown,
            is_charging: false,
            wireless: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::PowerLevel;

    #[test]
    fn power_level_uses_xinput_compatible_ranges() {
        assert_eq!(PowerLevel::from_percent(0), PowerLevel::Empty);
        assert_eq!(PowerLevel::from_percent(10), PowerLevel::Empty);
        assert_eq!(PowerLevel::from_percent(11), PowerLevel::Low);
        assert_eq!(PowerLevel::from_percent(40), PowerLevel::Medium);
        assert_eq!(PowerLevel::from_percent(70), PowerLevel::Full);
        assert_eq!(PowerLevel::from_percent(100), PowerLevel::Full);
    }
}
