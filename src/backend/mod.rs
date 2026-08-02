//! 输入后端抽象层
//!
//! `InputBackend` 统一事件模型（`BackendEvent`），后端之间可运行时切换：
//! - `WgiBackend`（默认）：Windows.Gaming.Input 直连，无 8ms 采样上限（真实报告率）、
//!   无 4 手柄限制、按钮映射直接正确；仅标准 Xbox 类设备
//! - `GilrsBackend`：gilrs 0.11，Windows 上走 WGI，支持 PS/Switch 等非 Xbox 设备
//!   （RawGameController + SDL 映射），但报告率受 gilrs 内置 8ms 采样钳制（≤125Hz）
//! - `XInputBackend`：windows-rs XInput，仅 XInput 兼容设备，最多 4 槽位（保留对比/兼容）
//!
//! 事件语义：**只在值变化时产生事件**（静止 = 无事件），与统计模块的"只记录运动点"设计一致。

pub mod gilrs_backend;
pub mod wgi_backend;
pub mod xinput_backend;

use crate::types::{BackendEvent, DeviceId, VibrationCapability};
use anyhow::Result;
use std::time::Duration;

/// 后端类型（运行时切换）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// WGI 直连（默认）
    Wgi,
    /// gilrs（支持非 Xbox 设备的 SDL 映射）
    Gilrs,
    /// XInput
    XInput,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::Wgi => "wgi",
            BackendKind::Gilrs => "gilrs",
            BackendKind::XInput => "xinput",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "wgi" => Some(BackendKind::Wgi),
            "gilrs" => Some(BackendKind::Gilrs),
            "xinput" => Some(BackendKind::XInput),
            _ => None,
        }
    }
}

/// 输入后端接口
///
/// 实现要求：
/// - 线程安全：`poll_events` 会在采集线程被独占调用
/// - 事件只在值变化时产生
/// - 失败时返回 Err，由采集线程记录日志并继续（不崩溃）
pub trait InputBackend: Send {
    /// 后端名称（显示用）
    fn name(&self) -> &'static str;

    /// 拉取本周期的事件（追加到 out）
    fn poll_events(&mut self, out: &mut Vec<BackendEvent>) -> Result<()>;

    /// 建议采集线程的下一次轮询间隔。后端可在无设备时降低唤醒频率。
    fn poll_interval(&self) -> Duration {
        Duration::from_millis(1)
    }

    /// 后端上报率 Hz（轮询型后端如 XInput 可提供；事件驱动后端返回 None，
    /// 此时 drop_rate 等依赖"期望采样数"的指标不可计算）
    fn report_rate_hz(&self) -> Option<f64> {
        None
    }

    /// 取出当前报告率估算并重置窗口（供采集线程定期调用；默认与 report_rate_hz 相同）
    fn take_report_rate(&mut self) -> Option<f64> {
        self.report_rate_hz()
    }

    /// 查询设备的震动能力（UI 据此显示/隐藏马达滑杆）
    ///
    /// 默认实现返回不支持；各后端按协议能力覆盖。
    fn vibration_capability(&mut self, _device: DeviceId) -> VibrationCapability {
        VibrationCapability::unsupported()
    }

    /// 设置设备震动（各值 0.0-1.0：左马达/右马达/左扳机/右扳机）
    ///
    /// 默认实现为 no-op（不支持的后端不报错，UI 会隐藏滑杆）。
    fn set_vibration(
        &mut self,
        _device: DeviceId,
        _left: f32,
        _right: f32,
        _left_trigger: f32,
        _right_trigger: f32,
    ) -> Result<()> {
        Ok(())
    }
}

/// 创建后端实例
pub fn create_backend(kind: BackendKind, debug_virtual: bool) -> Result<Box<dyn InputBackend>> {
    match kind {
        BackendKind::Wgi => Ok(Box::new(wgi_backend::WgiBackend::new()?)),
        BackendKind::Gilrs => Ok(Box::new(gilrs_backend::GilrsBackend::new()?)),
        BackendKind::XInput => Ok(Box::new(xinput_backend::XInputBackend::new(debug_virtual)?)),
    }
}
