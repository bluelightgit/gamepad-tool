//! gilrs 输入后端（默认）
//!
//! Windows 上 gilrs 0.11 默认使用 Windows.Gaming.Input（WGI）：
//! - 标准 Xbox 类设备走 `Gamepad` class
//! - 非标准设备（PS/Switch 等 HID 手柄）通过 `RawGameController` + SDL 映射
//!
//! 关键配置：`with_default_filters(false)` 关闭 gilrs 内置的 deadzone(0.1)/Jitter
//! 过滤器，保证统计模块拿到的是无裁剪的原始数据。

use crate::backend::InputBackend;
use crate::types::{
    Axis, BackendEvent, ButtonIdx, DeviceDescriptor, DeviceId, PowerInfo, PowerLevel,
};
use anyhow::{anyhow, Result};
use gilrs::{Axis as GAxis, Button as GButton, Event, EventType, Gilrs, GilrsBuilder};
use std::collections::HashMap;

/// gilrs 后端
pub struct GilrsBackend {
    gilrs: Gilrs,
    /// gilrs 内部 id → 我们的稳定 DeviceId
    id_map: HashMap<gilrs::GamepadId, DeviceId>,
    next_id: DeviceId,
}

impl GilrsBackend {
    pub fn new() -> Result<Self> {
        let gilrs = GilrsBuilder::new()
            // 关键：关闭默认过滤器（deadzone 0.1 + Jitter + axis_dpad_to_button）
            // 否则轴值会被裁剪，统计数据失真
            .with_default_filters(false)
            .build()
            .map_err(|e| anyhow!("gilrs 初始化失败（Windows 需要 10.0.1703+ 以使用 WGI）: {e:?}"))?;

        let mut backend = Self {
            gilrs,
            id_map: HashMap::new(),
            next_id: 0,
        };

        // 初始扫描：为已连接的设备生成 Connected 事件
        let ids: Vec<gilrs::GamepadId> = backend.gilrs.gamepads().map(|(id, _)| id).collect();
        for id in ids {
            backend.register_connected(id);
        }

        Ok(backend)
    }

    /// 分配/复用稳定 DeviceId
    fn get_device_id(&mut self, gilrs_id: gilrs::GamepadId) -> DeviceId {
        if let Some(&id) = self.id_map.get(&gilrs_id) {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.id_map.insert(gilrs_id, id);
        id
    }

    /// 生成 Connected 事件（初始扫描 & 热插拔共用）
    fn register_connected(&mut self, gilrs_id: gilrs::GamepadId) -> Option<BackendEvent> {
        let device_id = self.get_device_id(gilrs_id);
        let gamepad = self.gilrs.connected_gamepad(gilrs_id)?;

        let (level, charging) = match gamepad.power_info() {
            gilrs::PowerInfo::Unknown => (PowerLevel::Unknown, None),
            gilrs::PowerInfo::Wired => (PowerLevel::Full, Some(true)),
            gilrs::PowerInfo::Discharging(_) => (PowerLevel::Low, None),
            gilrs::PowerInfo::Charging(_) => (PowerLevel::Medium, Some(true)),
            gilrs::PowerInfo::Charged => (PowerLevel::Full, Some(false)),
        };

        let guid = format!(
            "{:04x}:{:04x}",
            gamepad.vendor_id().unwrap_or(0),
            gamepad.product_id().unwrap_or(0)
        );

        Some(BackendEvent::Connected(DeviceDescriptor {
            id: device_id,
            name: gamepad.name().to_string(),
            vendor_id: gamepad.vendor_id(),
            product_id: gamepad.product_id(),
            guid,
            is_standard: true,
            power: PowerInfo {
                level,
                is_charging: charging.unwrap_or(false),
            },
        }))
    }
}

impl InputBackend for GilrsBackend {
    fn name(&self) -> &'static str {
        "gilrs (WGI)"
    }

    fn poll_events(&mut self, out: &mut Vec<BackendEvent>) -> Result<()> {
        while let Some(Event { id, event, .. }) = self.gilrs.next_event() {
            match event {
                EventType::Connected => {
                    if let Some(ev) = self.register_connected(id) {
                        out.push(ev);
                    }
                }
                EventType::Disconnected | EventType::Dropped => {
                    if let Some(&device_id) = self.id_map.get(&id) {
                        out.push(BackendEvent::Disconnected(device_id));
                        self.id_map.remove(&id);
                    }
                }
                EventType::AxisChanged(axis, value, _code) => {
                    let device_id = self.get_device_id(id);
                    if let Some(a) = map_axis(axis) {
                        out.push(BackendEvent::AxisChanged {
                            device: device_id,
                            axis: a,
                            value,
                        });
                    }
                }
                EventType::ButtonPressed(button, _state) => {
                    let device_id = self.get_device_id(id);
                    if let Some(b) = map_button(button) {
                        out.push(BackendEvent::ButtonChanged {
                            device: device_id,
                            button: b,
                            pressed: true,
                            value: 1.0,
                        });
                    }
                }
                EventType::ButtonReleased(button, _state) => {
                    let device_id = self.get_device_id(id);
                    if let Some(b) = map_button(button) {
                        out.push(BackendEvent::ButtonChanged {
                            device: device_id,
                            button: b,
                            pressed: false,
                            value: 0.0,
                        });
                    }
                }
                EventType::ButtonChanged(button, value, _state) => {
                    let device_id = self.get_device_id(id);
                    if let Some(b) = map_button(button) {
                        out.push(BackendEvent::ButtonChanged {
                            device: device_id,
                            button: b,
                            pressed: value > 0.0,
                            value,
                        });
                    }
                }
                _ => {} // ForceFeedback 事件等忽略
            }
        }
        Ok(())
    }
}

/// gilrs 轴 → 统一轴（Y 轴方向：gilrs 统一布局 Y+ 向上，与我们的坐标系一致）
fn map_axis(axis: GAxis) -> Option<Axis> {
    match axis {
        GAxis::LeftStickX => Some(Axis::LeftX),
        GAxis::LeftStickY => Some(Axis::LeftY),
        GAxis::RightStickX => Some(Axis::RightX),
        GAxis::RightStickY => Some(Axis::RightY),
        // LeftZ/RightZ（油门类）、DPadX/DPadY 忽略：D-pad 由按钮事件覆盖
        _ => None,
    }
}

/// gilrs 按钮 → 统一按钮
fn map_button(button: GButton) -> Option<ButtonIdx> {
    match button {
        GButton::South => Some(ButtonIdx::A),
        GButton::East => Some(ButtonIdx::B),
        GButton::West => Some(ButtonIdx::X),
        GButton::North => Some(ButtonIdx::Y),
        GButton::LeftTrigger => Some(ButtonIdx::LeftTrigger),
        GButton::RightTrigger => Some(ButtonIdx::RightTrigger),
        GButton::Select => Some(ButtonIdx::Back),
        GButton::Start => Some(ButtonIdx::Start),
        GButton::LeftThumb => Some(ButtonIdx::LeftThumb),
        GButton::RightThumb => Some(ButtonIdx::RightThumb),
        GButton::DPadUp => Some(ButtonIdx::DPadUp),
        GButton::DPadDown => Some(ButtonIdx::DPadDown),
        GButton::DPadLeft => Some(ButtonIdx::DPadLeft),
        GButton::DPadRight => Some(ButtonIdx::DPadRight),
        // C/Z/Mode/未知按钮忽略（非标准布局）
        _ => None,
    }
}
