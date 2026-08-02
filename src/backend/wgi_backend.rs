//! WGI 直连后端（默认后端）
//!
//! 直接使用 Windows.Gaming.Input（windows crate），不经过 gilrs：
//!
//! 解决的问题：
//! 1. **8ms 采样上限**：gilrs-core 的 WGI 后台线程硬编码每 8ms 读一次
//!    GetCurrentReading（EVENT_THREAD_SLEEP_TIME=8），导致任何手柄的
//!    事件率/报告率都被钳制在 ≤125Hz。这里由采集线程 1ms 高频直读，
//!    用 reading 的 Timestamp 变化率测量**真实报告率**（>125Hz 可测）。
//! 2. **按钮映射**：GamepadButtons 位域直接对应 LB/RB/LT/RT/Menu/View/DPad，
//!    修正 gilrs 把 LB/RB 映射成 LeftTrigger/RightTrigger 的命名缺陷。
//! 3. **4 手柄限制**：RawGameController 枚举无 XInput 的 4 槽限制。
//!
//! 局限（P2）：非标准 HID 设备（DS4/DualSense/Switch Pro 等）需要 SDL 映射
//! 才能还原按钮布局，目前仅接入标准 Xbox 类设备（Gamepad::FromGameController
//! 成功者）；非标准设备请用 `--backend gilrs`。

use crate::backend::InputBackend;
use crate::types::{
    Axis, BackendEvent, ButtonIdx, DeviceDescriptor, DeviceId, PowerInfo, PowerLevel,
    VibrationCapability,
};
use anyhow::Result;
use log::{info, warn};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Foundation::EventHandler;
use windows::Gaming::Input::{
    Gamepad as WgiGamepad, GamepadButtons, GamepadReading, GamepadVibration, RawGameController,
};
use windows::Win32::UI::Input::XboxController::{
    XInputGetBatteryInformation, BATTERY_DEVTYPE, XINPUT_BATTERY_INFORMATION,
};

/// 轴变化阈值（消除微抖/噪声事件风暴，约 0.5% 行程）
const AXIS_CHANGE_THRESHOLD: f32 = 0.005;
/// 扳机变化阈值
const TRIGGER_CHANGE_THRESHOLD: f32 = 0.005;
/// 报告率统计窗口（秒），窗口结束后自重置
const RATE_WINDOW_SECS: f64 = 1.0;
/// 事件订阅不可用时的热插拔兜底扫描间隔。
const HOTPLUG_FALLBACK_INTERVAL: Duration = Duration::from_millis(500);
/// 即使事件订阅成功也保留极低频自愈扫描，处理驱动漏事件。
const HOTPLUG_RECOVERY_INTERVAL: Duration = Duration::from_secs(10);

/// 单个标准设备
struct WgiDevice {
    non_roamable_id: String,
    /// 保留 RawGameController 以读取电池/无线状态（热插拔时刷新）
    _controller: RawGameController,
    gamepad: WgiGamepad,
    device_id: DeviceId,
    battery: PowerInfo,
    /// 上次 reading 时间戳（用于报告率统计：不同 timestamp = 一次新报告）
    prev_timestamp: u64,
    prev_buttons: [bool; 16],
    prev_axes: [f32; 4],
    prev_triggers: [f32; 2],
}

/// WGI 直连后端
pub struct WgiBackend {
    devices: Vec<WgiDevice>,
    next_id: DeviceId,
    /// 报告率窗口内累计的报告次数（所有设备合并）
    rate_events: u64,
    rate_window_start: Instant,
    last_hotplug_scan: Instant,
    hotplug_dirty: Arc<AtomicBool>,
    added_token: Option<i64>,
    removed_token: Option<i64>,
}

impl WgiBackend {
    pub fn new() -> Result<Self> {
        info!("正在创建 WGI 直连后端...");
        let now = Instant::now();
        let hotplug_dirty = Arc::new(AtomicBool::new(true));
        let added_flag = hotplug_dirty.clone();
        let added_token = RawGameController::RawGameControllerAdded(&EventHandler::new(
            move |_, _| {
                added_flag.store(true, Ordering::Release);
                Ok(())
            },
        ))
        .map_err(|error| warn!("WGI 热插拔接入事件注册失败，将使用轮询兜底: {error}"))
        .ok();
        let removed_flag = hotplug_dirty.clone();
        let removed_token = RawGameController::RawGameControllerRemoved(&EventHandler::new(
            move |_, _| {
                removed_flag.store(true, Ordering::Release);
                Ok(())
            },
        ))
        .map_err(|error| warn!("WGI 热插拔移除事件注册失败，将使用轮询兜底: {error}"))
        .ok();
        Ok(Self {
            devices: Vec::new(),
            next_id: 0,
            rate_events: 0,
            rate_window_start: now,
            last_hotplug_scan: now - HOTPLUG_FALLBACK_INTERVAL,
            hotplug_dirty,
            added_token,
            removed_token,
        })
    }

    /// 枚举当前所有标准 Xbox 类设备（RawGameController 无 4 槽限制）
    fn enumerate(&self) -> Vec<(RawGameController, WgiGamepad, String)> {
        let mut result = Vec::new();
        if let Ok(controllers) = RawGameController::RawGameControllers() {
            // 注意：用 Size/GetAt 而非 into_iter（gilrs issue#132：steam 环境下
            // into_iter 会触发未处理异常）
            let count = controllers.Size().unwrap_or_default();
            for index in 0..count {
                if let Ok(controller) = controllers.GetAt(index) {
                    if let Ok(gamepad) = WgiGamepad::FromGameController(&controller) {
                        let id = controller
                            .NonRoamableId()
                            .map(|s| s.to_string())
                            .unwrap_or_default();
                        result.push((controller, gamepad, id));
                    }
                }
            }
        }
        result
    }

    /// 新设备接入（读取初始状态，不产生 diff 事件）
    fn register_device(
        &mut self,
        controller: &RawGameController,
        gamepad: &WgiGamepad,
        non_roamable_id: &str,
        user_index: usize,
    ) -> Option<BackendEvent> {
        let device_id = self.next_id;
        self.next_id += 1;

        let vendor = controller.HardwareVendorId().unwrap_or(0);
        let product = controller.HardwareProductId().unwrap_or(0);
        let is_wireless = controller.IsWireless().unwrap_or(false);
        let name = if vendor == 0x045e {
            if is_wireless {
                "Xbox Wireless Controller"
            } else {
                "Xbox Controller"
            }
        } else {
            "WGI Gamepad"
        };

        let battery = Self::read_battery(controller, user_index);

        // 初始读数填充 prev（首次不产生事件，避免开机瞬间的虚假按下）
        let reading = gamepad.GetCurrentReading().ok();
        let prev_timestamp = reading.as_ref().map(|r| r.Timestamp).unwrap_or(0);
        let prev_buttons = reading
            .as_ref()
            .map(Self::buttons_from_reading)
            .unwrap_or([false; 16]);
        let prev_axes = reading
            .as_ref()
            .map(Self::axes_from_reading)
            .unwrap_or([0.0; 4]);
        let prev_triggers = reading
            .as_ref()
            .map(Self::triggers_from_reading)
            .unwrap_or([0.0; 2]);

        info!(
            "WGI 设备接入: {} vid={:04x} pid={:04x} id={} wireless={} battery={:?}",
            name, vendor, product, device_id, battery.wireless, battery.level
        );

        self.devices.push(WgiDevice {
            non_roamable_id: non_roamable_id.to_string(),
            _controller: controller.clone(),
            gamepad: gamepad.clone(),
            device_id,
            battery,
            prev_timestamp,
            prev_buttons,
            prev_axes,
            prev_triggers,
        });

        Some(BackendEvent::Connected(DeviceDescriptor {
            id: device_id,
            name: name.to_string(),
            vendor_id: Some(vendor),
            product_id: Some(product),
            guid: format!("{:04x}:{:04x}", vendor, product),
            is_standard: true,
            power: self.devices.last().unwrap().battery.clone(),
        }))
    }

    /// XInput 连接方式辅助判定（真机实测可靠）
    ///
    /// - Some(true)  = 无线（ALKALINE/NIMH 电池类型）
    /// - Some(false) = 有线（WIRED：USB 供电）
    /// - None        = 无法判定（无该槽位 / DISCONNECTED 蓝牙不可靠 / 其他）
    fn xinput_wireless_hint(user_index: usize) -> Option<bool> {
        if user_index >= 4 {
            return None;
        }
        let mut info = XINPUT_BATTERY_INFORMATION::default();
        let hr = unsafe {
            XInputGetBatteryInformation(user_index as u32, BATTERY_DEVTYPE(0), &mut info)
        };
        if hr != 0 {
            return None; // 槽位无设备
        }
        match info.BatteryType.0 {
            0x02 | 0x03 => Some(true), // ALKALINE / NIMH
            0x01 => Some(false),       // WIRED
            _ => None,                 // DISCONNECTED(0x00) 等：回退 WGI 判定
        }
    }

    /// 读取电池信息（BatteryReport 为可选 IReference；user_index 用于 XInput 辅助判定）
    ///
    /// 连接方式判定（三轮真机修正后定稿）：
    /// 1. 优先用 **XInputGetBatteryInformation**（真机实测对 Razer 等第三方手柄可靠）：
    ///    ALKALINE/NIMH = 无线；WIRED = 有线；DISCONNECTED（蓝牙 Xbox 已知不可靠，
    ///    PadForge#187）跳过。
    /// 2. 无 XInput 信号时回退 WGI 电池状态：仅 Discharging（放电）= 无线，
    ///    Charging/Idle/NotPresent/Unknown 一律有线。
    /// 3. IsWireless() 返回硬件无线能力（Xbox 无线手柄插 USB 也 true），
    ///    两次真机实测都误判有线为无线，彻底弃用。
    fn read_battery(controller: &RawGameController, user_index: usize) -> PowerInfo {
        let wireless = Self::xinput_wireless_hint(user_index).unwrap_or_else(|| {
            controller
                .TryGetBatteryReport()
                .ok()
                .and_then(|r| r.Status().ok())
                .map(|s| s == windows::System::Power::BatteryStatus::Discharging)
                .unwrap_or(false)
        });

        let Ok(report) = controller.TryGetBatteryReport() else {
            return PowerInfo {
                level: PowerLevel::Unknown,
                is_charging: false,
                wireless,
            };
        };
        let design = report
            .DesignCapacityInMilliwattHours()
            .ok()
            .and_then(|v| v.Value().ok());
        let remaining = report
            .RemainingCapacityInMilliwattHours()
            .ok()
            .and_then(|v| v.Value().ok());
        let is_charging = report
            .ChargeRateInMilliwatts()
            .ok()
            .and_then(|v| v.Value().ok())
            .is_some_and(|rate| rate > 0);
        let Some((design, remaining)) = design.zip(remaining) else {
            return PowerInfo {
                level: PowerLevel::Unknown,
                is_charging,
                wireless,
            };
        };
        if design <= 0 {
            return PowerInfo {
                level: PowerLevel::Unknown,
                is_charging,
                wireless,
            };
        }
        let pct = (remaining as f32 / design as f32) * 100.0;
        let level = if pct >= 75.0 {
            PowerLevel::Full
        } else if pct >= 40.0 {
            PowerLevel::Medium
        } else if pct > 10.0 {
            PowerLevel::Low
        } else {
            PowerLevel::Empty
        };
        PowerInfo {
            level,
            is_charging,
            wireless,
        }
    }

    /// 按钮位域 → 16 位数组（与 ButtonIdx 索引对齐）
    fn buttons_from_reading(r: &GamepadReading) -> [bool; 16] {
        let mut b = [false; 16];
        let map = [
            (GamepadButtons::A, ButtonIdx::A),
            (GamepadButtons::B, ButtonIdx::B),
            (GamepadButtons::X, ButtonIdx::X),
            (GamepadButtons::Y, ButtonIdx::Y),
            (GamepadButtons::LeftShoulder, ButtonIdx::LeftShoulder),
            (GamepadButtons::RightShoulder, ButtonIdx::RightShoulder),
            (GamepadButtons::View, ButtonIdx::Back),
            (GamepadButtons::Menu, ButtonIdx::Start),
            (GamepadButtons::LeftThumbstick, ButtonIdx::LeftThumb),
            (GamepadButtons::RightThumbstick, ButtonIdx::RightThumb),
            (GamepadButtons::DPadUp, ButtonIdx::DPadUp),
            (GamepadButtons::DPadDown, ButtonIdx::DPadDown),
            (GamepadButtons::DPadLeft, ButtonIdx::DPadLeft),
            (GamepadButtons::DPadRight, ButtonIdx::DPadRight),
        ];
        for (flag, idx) in map {
            b[idx.index()] = r.Buttons.contains(flag);
        }
        b
    }

    /// 轴数组（统一坐标系 Y+ 向上；WGI 原生 Y+ 向上，直接透传）
    fn axes_from_reading(r: &GamepadReading) -> [f32; 4] {
        [
            r.LeftThumbstickX as f32,
            r.LeftThumbstickY as f32,
            r.RightThumbstickX as f32,
            r.RightThumbstickY as f32,
        ]
    }

    fn triggers_from_reading(r: &GamepadReading) -> [f32; 2] {
        [r.LeftTrigger as f32, r.RightTrigger as f32]
    }

    /// 单设备 diff → 事件
    fn emit_diff(dev: &mut WgiDevice, r: &GamepadReading, out: &mut Vec<BackendEvent>) {
        // 数字按钮（含肩键：WGI 位域直接正确，无 gilrs 的命名混乱）
        let buttons = Self::buttons_from_reading(r);
        for (i, pressed) in buttons.into_iter().enumerate() {
            if pressed != dev.prev_buttons[i] {
                out.push(BackendEvent::ButtonChanged {
                    device: dev.device_id,
                    button: ButtonIdx::from_index(i),
                    pressed,
                    value: if pressed { 1.0 } else { 0.0 },
                });
                dev.prev_buttons[i] = pressed;
            }
        }

        // 轴
        let axes = Self::axes_from_reading(r);
        let axis_ids = [Axis::LeftX, Axis::LeftY, Axis::RightX, Axis::RightY];
        for i in 0..4 {
            if (axes[i] - dev.prev_axes[i]).abs() >= AXIS_CHANGE_THRESHOLD {
                out.push(BackendEvent::AxisChanged {
                    device: dev.device_id,
                    axis: axis_ids[i],
                    value: axes[i],
                });
                dev.prev_axes[i] = axes[i];
            }
        }

        // 扳机（模拟量）
        let triggers = Self::triggers_from_reading(r);
        let trigger_ids = [ButtonIdx::LeftTrigger, ButtonIdx::RightTrigger];
        for i in 0..2 {
            if (triggers[i] - dev.prev_triggers[i]).abs() >= TRIGGER_CHANGE_THRESHOLD {
                out.push(BackendEvent::ButtonChanged {
                    device: dev.device_id,
                    button: trigger_ids[i],
                    pressed: triggers[i] > 0.0,
                    value: triggers[i],
                });
                dev.prev_triggers[i] = triggers[i];
            }
        }
    }
}

impl InputBackend for WgiBackend {
    fn name(&self) -> &'static str {
        "wgi"
    }

    fn poll_events(&mut self, out: &mut Vec<BackendEvent>) -> Result<()> {
        // 1. 系统事件触发枚举；订阅失败时低频轮询，另保留 10s 自愈扫描。
        let now = Instant::now();
        let event_driven = self.added_token.is_some() && self.removed_token.is_some();
        let fallback_interval = if event_driven {
            HOTPLUG_RECOVERY_INTERVAL
        } else {
            HOTPLUG_FALLBACK_INTERVAL
        };
        let hotplug_changed = self.hotplug_dirty.swap(false, Ordering::AcqRel);
        if hotplug_changed || now.duration_since(self.last_hotplug_scan) >= fallback_interval {
            let current = self.enumerate();
            let found_ids: HashSet<&str> = current
                .iter()
                .map(|(_, _, non_roamable_id)| non_roamable_id.as_str())
                .collect();

            for (user_index, (controller, gamepad, non_roamable_id)) in current.iter().enumerate() {
                let exists = self
                    .devices
                    .iter()
                    .any(|d| d.non_roamable_id == *non_roamable_id);
                if !exists {
                    if let Some(ev) =
                        self.register_device(controller, gamepad, non_roamable_id, user_index)
                    {
                        out.push(ev);
                    }
                }
            }

            // 2. 拔出检测
            self.devices.retain(|dev| {
                if found_ids.contains(dev.non_roamable_id.as_str()) {
                    true
                } else {
                    warn!("设备拔出: id={}", dev.device_id);
                    out.push(BackendEvent::Disconnected(dev.device_id));
                    false
                }
            });
            self.last_hotplug_scan = now;
        }

        // 3. 读取状态 + diff
        for dev in &mut self.devices {
            if let Ok(reading) = dev.gamepad.GetCurrentReading() {
                // 报告率：不同 timestamp = 一次新报告（值未变也会计数）
                if reading.Timestamp != dev.prev_timestamp {
                    self.rate_events += 1;
                    dev.prev_timestamp = reading.Timestamp;
                }
                Self::emit_diff(dev, &reading, out);
            }
        }

        Ok(())
    }

    fn poll_interval(&self) -> Duration {
        if self.devices.is_empty() {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(1)
        }
    }

    fn report_rate_hz(&self) -> Option<f64> {
        let elapsed = self.rate_window_start.elapsed().as_secs_f64();
        if elapsed >= RATE_WINDOW_SECS && self.rate_events > 0 {
            Some(self.rate_events as f64 / elapsed)
        } else {
            None
        }
    }

    fn take_report_rate(&mut self) -> Option<f64> {
        let rate = self.report_rate_hz();
        self.rate_events = 0;
        self.rate_window_start = Instant::now();
        rate
    }

    fn vibration_capability(&mut self, device: DeviceId) -> VibrationCapability {
        // 标准 Xbox 类设备（本后端只接入此类）默认 4 马达（左右 + 扳机）
        if self.devices.iter().any(|d| d.device_id == device) {
            VibrationCapability {
                supported: true,
                left_motor: true,
                right_motor: true,
                trigger_motors: true,
                description: "WGI：4 马达（左右 + 扳机）",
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
        left_trigger: f32,
        right_trigger: f32,
    ) -> Result<()> {
        if let Some(dev) = self.devices.iter_mut().find(|d| d.device_id == device) {
            dev.gamepad.SetVibration(GamepadVibration {
                LeftMotor: f64::from(left.clamp(0.0, 1.0)),
                RightMotor: f64::from(right.clamp(0.0, 1.0)),
                LeftTrigger: f64::from(left_trigger.clamp(0.0, 1.0)),
                RightTrigger: f64::from(right_trigger.clamp(0.0, 1.0)),
            })?;
        }
        Ok(())
    }
}

impl Drop for WgiBackend {
    fn drop(&mut self) {
        if let Some(token) = self.added_token.take() {
            let _ = RawGameController::RemoveRawGameControllerAdded(token);
        }
        if let Some(token) = self.removed_token.take() {
            let _ = RawGameController::RemoveRawGameControllerRemoved(token);
        }
    }
}
