//! XInput 输入后端（可选，运行时切换）
//!
//! 由原 `gamepad_xinput.rs` 改造而来，适配统一事件模型：
//! - 轮询 4 槽位，对比上次状态，**变化超过阈值才合成事件**（静止无事件）
//! - 轴值使用原始数据（XInput 无内置死区，归一化后直接上报）
//! - `report_rate_hz` 用 dwPacketNumber 变化率估算真实报告率
//!
//! 局限：仅 XInput 兼容设备（Xbox / 已装 XInput 驱动的第三方手柄），最多 4 槽位。

use crate::backend::InputBackend;
use crate::types::{
    Axis, BackendEvent, ButtonIdx, DeviceDescriptor, DeviceId, PowerInfo, PowerLevel,
    VibrationCapability,
};
use anyhow::Result;
use log::{info, warn};
use std::time::{Duration, Instant};

#[cfg(feature = "debug_virtual_pad")]
use rand::Rng;

use windows::Win32::{
    Foundation::ERROR_SUCCESS,
    UI::Input::XboxController::{
        XInputGetBatteryInformation, XInputGetCapabilities, XInputGetState, XInputSetState,
        BATTERY_DEVTYPE, BATTERY_LEVEL_EMPTY, BATTERY_LEVEL_FULL, BATTERY_LEVEL_LOW,
        BATTERY_LEVEL_MEDIUM, XINPUT_CAPABILITIES, XINPUT_FLAG_GAMEPAD, XINPUT_GAMEPAD_A,
        XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK, XINPUT_GAMEPAD_BUTTON_FLAGS,
        XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
        XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_START,
        XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE, XINPUT_VIBRATION,
    },
};

/// 轴变化阈值（约 164/32767），低于该值不产生事件（消除微抖/噪声事件风暴）
const AXIS_CHANGE_THRESHOLD: f32 = 0.005;
/// 扳机变化阈值
const TRIGGER_CHANGE_THRESHOLD: f32 = 0.005;
/// 包速率统计窗口（秒），窗口结束后自重置
const RATE_WINDOW_SECS: f64 = 1.0;
/// 未连接槽位降低探测频率；已连接槽位仍按采集线程频率读取。
const DISCONNECTED_PROBE_INTERVAL: Duration = Duration::from_millis(250);
/// 电量变化缓慢，低频刷新即可。
const POWER_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// 槽位状态（上一次轮询结果）
#[derive(Debug, Clone, Default)]
struct SlotState {
    connected: bool,
    axes: [f32; 4],
    buttons: [bool; 16],
    triggers: [f32; 2],
    packet_number: u32,
    power: PowerInfo,
}

/// XInput 后端
pub struct XInputBackend {
    slots: Vec<SlotState>,
    /// 包速率估算：窗口内累计包增量
    rate_delta: u64,
    rate_window_start: Instant,
    next_disconnected_probe: [Instant; 4],
    next_power_refresh: [Instant; 4],
    #[cfg(feature = "debug_virtual_pad")]
    debug_virtual: bool,
    #[cfg(feature = "debug_virtual_pad")]
    virtual_connected: bool,
    #[cfg(feature = "debug_virtual_pad")]
    virtual_step: i32,
    #[cfg(feature = "debug_virtual_pad")]
    virtual_button_step: i64,
}

impl XInputBackend {
    pub fn new(debug_virtual: bool) -> Result<Self> {
        #[cfg(not(feature = "debug_virtual_pad"))]
        let _ = debug_virtual;
        info!("正在创建 XInput 后端...");
        let now = Instant::now();
        Ok(Self {
            slots: vec![SlotState::default(); 4],
            rate_delta: 0,
            rate_window_start: now,
            next_disconnected_probe: [now; 4],
            next_power_refresh: [now; 4],
            #[cfg(feature = "debug_virtual_pad")]
            debug_virtual,
            #[cfg(feature = "debug_virtual_pad")]
            virtual_connected: false,
            #[cfg(feature = "debug_virtual_pad")]
            virtual_step: i32::MIN,
            #[cfg(feature = "debug_virtual_pad")]
            virtual_button_step: i64::MIN,
        })
    }

    /// XInput 只提供原始四档电量，不转换成百分比。
    fn read_power(slot: usize) -> PowerInfo {
        let mut battery_info = Default::default();
        let result = unsafe {
            XInputGetBatteryInformation(slot as u32, BATTERY_DEVTYPE(0u8), &mut battery_info)
        };
        if result != ERROR_SUCCESS.0 {
            return PowerInfo::default();
        }
        let wireless = matches!(battery_info.BatteryType.0, 0x02 | 0x03);
        let level = if wireless {
            match battery_info.BatteryLevel {
                BATTERY_LEVEL_EMPTY => PowerLevel::Empty,
                BATTERY_LEVEL_LOW => PowerLevel::Low,
                BATTERY_LEVEL_MEDIUM => PowerLevel::Medium,
                BATTERY_LEVEL_FULL => PowerLevel::Full,
                _ => PowerLevel::Unknown,
            }
        } else {
            PowerLevel::Unknown
        };
        PowerInfo {
            percent: None,
            level,
            is_charging: false,
            wireless,
        }
    }

    fn slot_events(&mut self, slot: usize, out: &mut Vec<BackendEvent>) {
        let now = Instant::now();
        let mut state = XINPUT_STATE::default();
        let result = unsafe { XInputGetState(slot as u32, &mut state) };
        let connected = result == ERROR_SUCCESS.0;

        let prev = &mut self.slots[slot];

        if connected {
            let gamepad = &state.Gamepad;
            let packet = state.dwPacketNumber;

            // 包速率统计（仅统计包变化）
            if packet != prev.packet_number {
                self.rate_delta += u64::from(if packet >= prev.packet_number {
                    packet - prev.packet_number
                } else {
                    packet // 回绕
                });
                prev.packet_number = packet;
            }

            // 轴（统一坐标系 Y+ 向上；XInput sThumbLY 正值 = 上，直接透传）
            let axes = [
                gamepad.sThumbLX as f32 / 32767.0,
                gamepad.sThumbLY as f32 / 32767.0,
                gamepad.sThumbRX as f32 / 32767.0,
                gamepad.sThumbRY as f32 / 32767.0,
            ];
            let axis_ids = [Axis::LeftX, Axis::LeftY, Axis::RightX, Axis::RightY];
            for (i, value) in axes.iter().enumerate() {
                if (value - prev.axes[i]).abs() >= AXIS_CHANGE_THRESHOLD {
                    out.push(BackendEvent::AxisChanged {
                        device: slot as DeviceId,
                        axis: axis_ids[i],
                        value: *value,
                    });
                    prev.axes[i] = *value;
                }
            }

            // 数字按钮
            for (button, flag) in BUTTONS_MAP.iter() {
                let pressed = gamepad.wButtons.contains(*flag);
                if pressed != prev.buttons[button.index()] {
                    out.push(BackendEvent::ButtonChanged {
                        device: slot as DeviceId,
                        button: *button,
                        pressed,
                        value: if pressed { 1.0 } else { 0.0 },
                    });
                    prev.buttons[button.index()] = pressed;
                }
            }

            // 扳机（模拟量）
            let triggers = [
                gamepad.bLeftTrigger as f32 / 255.0,
                gamepad.bRightTrigger as f32 / 255.0,
            ];
            let trigger_ids = [ButtonIdx::LeftTrigger, ButtonIdx::RightTrigger];
            for (i, value) in triggers.iter().enumerate() {
                if (value - prev.triggers[i]).abs() >= TRIGGER_CHANGE_THRESHOLD {
                    out.push(BackendEvent::ButtonChanged {
                        device: slot as DeviceId,
                        button: trigger_ids[i],
                        pressed: *value > 0.0,
                        value: *value,
                    });
                    prev.triggers[i] = *value;
                }
            }

            // 首次发现设备 → Connected
            if !prev.connected {
                info!("检测到 XInput 控制器 {slot}");
                let power = Self::read_power(slot);
                prev.power = power.clone();
                self.next_power_refresh[slot] = now + POWER_REFRESH_INTERVAL;
                out.push(BackendEvent::Connected(DeviceDescriptor {
                    id: slot as DeviceId,
                    name: format!("XInput Controller {slot}"),
                    vendor_id: None,
                    product_id: None,
                    interface_vendor_id: None,
                    interface_product_id: None,
                    guid: format!("xinput:{slot}"),
                    is_standard: true,
                    power,
                }));
                prev.connected = true;
            } else if now >= self.next_power_refresh[slot] {
                let power = Self::read_power(slot);
                self.next_power_refresh[slot] = now + POWER_REFRESH_INTERVAL;
                if power != prev.power {
                    prev.power = power.clone();
                    out.push(BackendEvent::PowerChanged {
                        device: slot as DeviceId,
                        power,
                    });
                }
            }
        } else if prev.connected {
            warn!("XInput 控制器 {slot} 已拔出");
            out.push(BackendEvent::Disconnected(slot as DeviceId));
            prev.connected = false;
            prev.power = PowerInfo::default();
        }
    }

    /// 虚拟调试控制器（debug_virtual_pad feature）：合成圆形轨迹 + 随机按钮
    #[cfg(feature = "debug_virtual_pad")]
    fn virtual_events(&mut self, out: &mut Vec<BackendEvent>) {
        use std::f64::consts::PI;

        const VDEV: DeviceId = u32::MAX - 1;

        // 首次调用时发送 Connected
        if !self.virtual_connected {
            self.virtual_connected = true;
            out.push(BackendEvent::Connected(DeviceDescriptor {
                id: VDEV,
                name: "Virtual Controller".into(),
                vendor_id: None,
                product_id: None,
                interface_vendor_id: None,
                interface_product_id: None,
                guid: "virtual:debug".into(),
                is_standard: true,
                power: PowerInfo {
                    percent: None,
                    level: PowerLevel::Full,
                    is_charging: true,
                    wireless: false,
                },
            }));
        }

        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let angle = (t * 2.0 * PI / 5.0).rem_euclid(2.0 * PI); // 5 秒一圈
        let radius = 0.8;
        let lx = (angle.cos() * radius) as f32;
        let ly = (angle.sin() * radius) as f32;

        // 圆形轨迹：每 1° 触发一组 X/Y 事件（5 秒一圈约 144 个轴事件/秒）。
        let step = (angle / (PI / 180.0)) as i32;
        if step != self.virtual_step {
            self.virtual_step = step;
            out.push(BackendEvent::AxisChanged {
                device: VDEV,
                axis: Axis::LeftX,
                value: lx,
            });
            out.push(BackendEvent::AxisChanged {
                device: VDEV,
                axis: Axis::LeftY,
                value: ly,
            });
        }

        // 按钮仅按 200ms 节拍模拟；避免每次后端轮询都制造大量无意义重绘。
        let button_step = (t * 5.0) as i64;
        if button_step == self.virtual_button_step {
            return;
        }
        self.virtual_button_step = button_step;
        let mut rng = rand::thread_rng();
        let buttons = [
            ButtonIdx::A,
            ButtonIdx::B,
            ButtonIdx::X,
            ButtonIdx::Y,
            ButtonIdx::LeftShoulder,
            ButtonIdx::RightShoulder,
            ButtonIdx::Back,
            ButtonIdx::Start,
            ButtonIdx::LeftThumb,
            ButtonIdx::RightThumb,
            ButtonIdx::DPadUp,
            ButtonIdx::DPadDown,
            ButtonIdx::DPadLeft,
            ButtonIdx::DPadRight,
        ];
        for button in buttons {
            if rng.gen_bool(0.08) {
                let pressed = rng.gen_bool(0.5);
                out.push(BackendEvent::ButtonChanged {
                    device: VDEV,
                    button,
                    pressed,
                    value: if pressed { 1.0 } else { 0.0 },
                });
            }
        }
    }
}

/// 按钮映射：统一 ButtonIdx → XINPUT 标志
const BUTTONS_MAP: [(ButtonIdx, XINPUT_GAMEPAD_BUTTON_FLAGS); 14] = [
    (ButtonIdx::A, XINPUT_GAMEPAD_A),
    (ButtonIdx::B, XINPUT_GAMEPAD_B),
    (ButtonIdx::X, XINPUT_GAMEPAD_X),
    (ButtonIdx::Y, XINPUT_GAMEPAD_Y),
    (ButtonIdx::LeftShoulder, XINPUT_GAMEPAD_LEFT_SHOULDER),
    (ButtonIdx::RightShoulder, XINPUT_GAMEPAD_RIGHT_SHOULDER),
    (ButtonIdx::Back, XINPUT_GAMEPAD_BACK),
    (ButtonIdx::Start, XINPUT_GAMEPAD_START),
    (ButtonIdx::LeftThumb, XINPUT_GAMEPAD_LEFT_THUMB),
    (ButtonIdx::RightThumb, XINPUT_GAMEPAD_RIGHT_THUMB),
    (ButtonIdx::DPadUp, XINPUT_GAMEPAD_DPAD_UP),
    (ButtonIdx::DPadDown, XINPUT_GAMEPAD_DPAD_DOWN),
    (ButtonIdx::DPadLeft, XINPUT_GAMEPAD_DPAD_LEFT),
    (ButtonIdx::DPadRight, XINPUT_GAMEPAD_DPAD_RIGHT),
];

impl InputBackend for XInputBackend {
    fn name(&self) -> &'static str {
        "xinput"
    }

    fn poll_events(&mut self, out: &mut Vec<BackendEvent>) -> Result<()> {
        let now = Instant::now();
        for slot in 0..4 {
            if self.slots[slot].connected || now >= self.next_disconnected_probe[slot] {
                self.slot_events(slot, out);
                if !self.slots[slot].connected {
                    self.next_disconnected_probe[slot] = now + DISCONNECTED_PROBE_INTERVAL;
                }
            }
        }

        #[cfg(feature = "debug_virtual_pad")]
        if self.debug_virtual {
            self.virtual_events(out);
        }

        Ok(())
    }

    fn poll_interval(&self) -> Duration {
        if self.slots.iter().any(|slot| slot.connected) {
            return Duration::from_millis(1);
        }
        #[cfg(feature = "debug_virtual_pad")]
        if self.debug_virtual {
            return Duration::from_millis(1);
        }
        Duration::from_millis(10)
    }

    fn report_rate_hz(&self) -> Option<f64> {
        let elapsed = self.rate_window_start.elapsed().as_secs_f64();
        if elapsed >= RATE_WINDOW_SECS && self.rate_delta > 0 {
            Some(self.rate_delta as f64 / elapsed)
        } else {
            None
        }
    }

    fn take_report_rate(&mut self) -> Option<f64> {
        let rate = self.report_rate_hz();
        self.rate_delta = 0;
        self.rate_window_start = Instant::now();
        rate
    }

    fn vibration_capability(&mut self, device: DeviceId) -> VibrationCapability {
        let slot = device as usize;
        if slot >= 4 || !self.slots[slot].connected {
            return VibrationCapability::unsupported();
        }
        let mut caps = XINPUT_CAPABILITIES::default();
        let result = unsafe { XInputGetCapabilities(slot as u32, XINPUT_FLAG_GAMEPAD, &mut caps) };
        if result != ERROR_SUCCESS.0 {
            return VibrationCapability::unsupported();
        }
        // caps.Vibration 的 wLeftMotorSpeed/wRightMotorSpeed 是马达支持位宽掩码，
        // 非 0 表示对应马达存在（XInput 无扳机马达）
        let left = caps.Vibration.wLeftMotorSpeed != 0;
        let right = caps.Vibration.wRightMotorSpeed != 0;
        VibrationCapability {
            supported: left || right,
            left_motor: left,
            right_motor: right,
            trigger_motors: false,
            description: "XInput：2 马达（无扳机震动）",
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
        let slot = device as usize;
        if slot >= 4 || !self.slots[slot].connected {
            return Ok(());
        }
        // 0.0-1.0 → 0-65535；失败（如设备不支持震动）静默忽略
        let vib = XINPUT_VIBRATION {
            wLeftMotorSpeed: (left.clamp(0.0, 1.0) * 65535.0) as u16,
            wRightMotorSpeed: (right.clamp(0.0, 1.0) * 65535.0) as u16,
        };
        unsafe {
            XInputSetState(slot as u32, &vib);
        }
        Ok(())
    }
}
