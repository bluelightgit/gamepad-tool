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
    VibrationCapability,
};
use anyhow::{anyhow, Result};
use gilrs::ff::{BaseEffect, BaseEffectType, EffectBuilder, Replay, Ticks};
use gilrs::{Axis as GAxis, Button as GButton, Event, EventType, Gilrs, GilrsBuilder};
use std::collections::HashMap;

/// gilrs 后端
pub struct GilrsBackend {
    gilrs: Gilrs,
    /// gilrs 内部 id → 我们的稳定 DeviceId
    id_map: HashMap<gilrs::GamepadId, DeviceId>,
    next_id: DeviceId,
    /// 轴式 D-pad 状态（[左, 右, 上, 下]，用于把 DPadX/DPadY 轴转成按钮事件）
    dpad_state: HashMap<DeviceId, [bool; 4]>,
    /// 轴式扳机状态（[LT, RT]，分级模拟量去重）
    trigger_state: HashMap<DeviceId, [f32; 2]>,
    /// 当前活动的力反馈效果（None = 未震动；drop 即停止）
    ff_effect: Option<gilrs::ff::Effect>,
    /// 上次应用的震动值（去重，避免滑块微调频繁重建效果）
    last_vibration: (f32, f32),
}

impl GilrsBackend {
    pub fn new() -> Result<Self> {
        let gilrs = GilrsBuilder::new()
            // 关键：关闭默认过滤器（deadzone 0.1 + Jitter + axis_dpad_to_button）
            // 否则轴值会被裁剪，统计数据失真
            .with_default_filters(false)
            .build()
            .map_err(|e| {
                anyhow!("gilrs 初始化失败（Windows 需要 10.0.1703+ 以使用 WGI）: {e:?}")
            })?;

        let mut backend = Self {
            gilrs,
            id_map: HashMap::new(),
            next_id: 0,
            dpad_state: HashMap::new(),
            trigger_state: HashMap::new(),
            ff_effect: None,
            last_vibration: (0.0, 0.0),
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

        let raw_power = gamepad.power_info();
        let (level, percent, charging) = match raw_power {
            gilrs::PowerInfo::Unknown => (PowerLevel::Unknown, None, false),
            gilrs::PowerInfo::Wired => (PowerLevel::Unknown, None, false),
            gilrs::PowerInfo::Discharging(percent) => {
                (PowerLevel::from_percent(percent), Some(percent), false)
            }
            gilrs::PowerInfo::Charging(percent) => {
                (PowerLevel::from_percent(percent), Some(percent), true)
            }
            gilrs::PowerInfo::Charged => (PowerLevel::Full, Some(100), false),
        };

        let wireless = matches!(
            raw_power,
            gilrs::PowerInfo::Discharging(_)
                | gilrs::PowerInfo::Charging(_)
                | gilrs::PowerInfo::Charged
        );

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
            interface_vendor_id: gamepad.vendor_id(),
            interface_product_id: gamepad.product_id(),
            guid,
            is_standard: true,
            power: PowerInfo {
                percent,
                level,
                is_charging: charging,
                wireless,
            },
        }))
    }

    /// 轴式扳机 → 分级按钮事件（gilrs 轴值 -1..1，未按时为 -1）
    fn emit_trigger(
        &mut self,
        device: DeviceId,
        button: ButtonIdx,
        value: f32,
        out: &mut Vec<BackendEvent>,
    ) {
        let v = ((value + 1.0) / 2.0).clamp(0.0, 1.0);
        let idx = if button == ButtonIdx::LeftTrigger {
            0
        } else {
            1
        };
        let prev = self.trigger_state.entry(device).or_insert([0.0f32, 0.0f32]);
        if (v - prev[idx]).abs() >= 0.005 {
            out.push(BackendEvent::ButtonChanged {
                device,
                button,
                pressed: v > 0.0,
                value: v,
            });
            prev[idx] = v;
        }
    }

    /// 轴式 D-pad → 按钮事件（gilrs 约定：DPadX +1=右/-1=左，DPadY +1=上/-1=下）
    fn emit_dpad(
        &mut self,
        device: DeviceId,
        axis: GAxis,
        value: f32,
        out: &mut Vec<BackendEvent>,
    ) {
        // 索引：0=左 1=右 2=上 3=下
        let pressed: Option<usize> = match axis {
            GAxis::DPadX => {
                if value >= 0.5 {
                    Some(1)
                } else if value <= -0.5 {
                    Some(0)
                } else {
                    None
                }
            }
            _ => {
                if value >= 0.5 {
                    Some(2)
                } else if value <= -0.5 {
                    Some(3)
                } else {
                    None
                }
            }
        };

        let state = self.dpad_state.entry(device).or_insert([false; 4]);

        // 释放已不在按下的方向
        for (i, &was) in state.iter().enumerate() {
            if was && Some(i) != pressed {
                out.push(BackendEvent::ButtonChanged {
                    device,
                    button: dpad_button(i),
                    pressed: false,
                    value: 0.0,
                });
            }
        }
        // 按下新方向
        if let Some(i) = pressed {
            if !state[i] {
                out.push(BackendEvent::ButtonChanged {
                    device,
                    button: dpad_button(i),
                    pressed: true,
                    value: 1.0,
                });
            }
        }
        *state = [false; 4];
        if let Some(i) = pressed {
            state[i] = true;
        }
    }
}

impl InputBackend for GilrsBackend {
    fn name(&self) -> &'static str {
        "gilrs"
    }

    fn vibration_capability(&mut self, device: DeviceId) -> VibrationCapability {
        let Some((&gilrs_id, _)) = self.id_map.iter().find(|(_, &dev)| dev == device) else {
            return VibrationCapability::unsupported();
        };
        let Some(gamepad) = self.gilrs.connected_gamepad(gilrs_id) else {
            return VibrationCapability::unsupported();
        };
        if gamepad.is_ff_supported() {
            VibrationCapability {
                supported: true,
                left_motor: true,
                right_motor: true,
                trigger_motors: false,
                description: "gilrs：2 马达（强/弱，无扳机震动）",
            }
        } else {
            VibrationCapability::unsupported()
        }
    }

    fn set_vibration(
        &mut self,
        device: DeviceId,
        left: f32,
        right: f32,
        _left_trigger: f32,
        _right_trigger: f32,
    ) -> Result<()> {
        let Some((&gilrs_id, _)) = self.id_map.iter().find(|(_, &dev)| dev == device) else {
            return Ok(());
        };
        let left = left.clamp(0.0, 1.0);
        let right = right.clamp(0.0, 1.0);

        // 全部归零：结束当前效果（drop 即停止）
        if left <= 0.001 && right <= 0.001 {
            self.ff_effect = None;
            return Ok(());
        }

        // 与上次值接近且效果已存在：跳过（滑块微调不必重建效果）
        let (pl, pr) = self.last_vibration;
        if self.ff_effect.is_some() && (left - pl).abs() < 0.05 && (right - pr).abs() < 0.05 {
            return Ok(());
        }
        self.last_vibration = (left, right);

        // 重建持续型效果：Strong=低频（左马达），Weak=高频（右马达）
        // gilrs 无扳机马达效果类型；play_for 取 1 小时作为“持续”
        let effect = EffectBuilder::new()
            .add_effect(BaseEffect {
                kind: BaseEffectType::Strong {
                    magnitude: (left * 65535.0) as u16,
                },
                scheduling: Replay {
                    play_for: Ticks::from_ms(3_600_000),
                    ..Default::default()
                },
                envelope: Default::default(),
            })
            .add_effect(BaseEffect {
                kind: BaseEffectType::Weak {
                    magnitude: (right * 65535.0) as u16,
                },
                scheduling: Replay {
                    play_for: Ticks::from_ms(3_600_000),
                    ..Default::default()
                },
                envelope: Default::default(),
            })
            .gamepads(&[gilrs_id])
            .finish(&mut self.gilrs)
            .map_err(|e| anyhow!("创建震动效果失败: {e:?}"))?;
        effect
            .play()
            .map_err(|e| anyhow!("播放震动效果失败: {e:?}"))?;
        self.ff_effect = Some(effect);
        Ok(())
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
                    match axis {
                        // 轴式 D-pad（with_default_filters(false) 关闭了 axis_dpad_to_button
                        // 过滤器，需要自己把 DPadX/DPadY 转成按钮事件）
                        GAxis::DPadX | GAxis::DPadY => {
                            self.emit_dpad(device_id, axis, value, out);
                        }
                        // 轴式扳机（部分设备 mapping 不完整时 LT/RT 以轴形式出现）→ 分级模拟量
                        GAxis::LeftZ => {
                            self.emit_trigger(device_id, ButtonIdx::LeftTrigger, value, out);
                        }
                        GAxis::RightZ => {
                            self.emit_trigger(device_id, ButtonIdx::RightTrigger, value, out);
                        }
                        _ => {
                            if let Some(a) = map_axis(axis) {
                                out.push(BackendEvent::AxisChanged {
                                    device: device_id,
                                    axis: a,
                                    value,
                                });
                            }
                        }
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
///
/// 注意 gilrs 的命名体系与直觉不同（对照 SDL 映射 / 官方 controller.svg）：
/// - `LeftTrigger` = SDL "leftshoulder" = **LB 肩键**
/// - `LeftTrigger2` = SDL "lefttrigger" = **LT 扳机**
///
/// 若按字面把 LeftTrigger 映射成 LeftTrigger，LB/RB 与 LT/RT 会整体错位（实测 bug）。
fn map_button(button: GButton) -> Option<ButtonIdx> {
    match button {
        GButton::South => Some(ButtonIdx::A),
        GButton::East => Some(ButtonIdx::B),
        GButton::West => Some(ButtonIdx::X),
        GButton::North => Some(ButtonIdx::Y),
        GButton::LeftTrigger => Some(ButtonIdx::LeftShoulder),
        GButton::RightTrigger => Some(ButtonIdx::RightShoulder),
        GButton::LeftTrigger2 => Some(ButtonIdx::LeftTrigger),
        GButton::RightTrigger2 => Some(ButtonIdx::RightTrigger),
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

/// D-pad 索引 → 按钮（0=左 1=右 2=上 3=下）
fn dpad_button(index: usize) -> ButtonIdx {
    match index {
        0 => ButtonIdx::DPadLeft,
        1 => ButtonIdx::DPadRight,
        2 => ButtonIdx::DPadUp,
        _ => ButtonIdx::DPadDown,
    }
}
