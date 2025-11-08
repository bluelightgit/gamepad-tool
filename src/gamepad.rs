//! 游戏手柄管理模块 - 简化架构，优化性能
//!
//! 使用接口分离模式来避免循环依赖：
//! - GamepadManager 定义接口
//! - XInputManager 实现接口，只依赖 types
//! - 通过 trait 实现解耦

use crate::gamepad_xinput::XInputManager;
use anyhow::{anyhow, Context, Result};
use log::info;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

// 导入所有需要的类型（仅依赖 types 模块）
use crate::types::{
    ButtonState, Direction, DirectionBins, DirectionMap, GamepadButton, GamepadDeviceInfo,
    GamepadHistoryPoint, GamepadState, PerformanceStats, PowerInfo, PowerLevel, RingBuffer,
};

/// XInput 接口 trait - 定义抽象接口
pub(crate) trait XInputInterface {
    fn is_controller_connected(&self, controller_id: u32) -> Result<bool>;
    fn get_device_info(&self, controller_id: u32) -> Result<GamepadDeviceInfo>;
    fn get_controller_state(&self, controller_id: u32) -> Result<GamepadState>;
    fn initialize(&self) -> Result<()>;
}

/// XInput 包装器 - 实际实现但避免循环导入
struct XInputManagerWrapper {
    manager: Arc<dyn XInputInterface + Send + Sync>,
}

/// 游戏手柄配置 - 序列化版本，避免循环依赖
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GamepadConfigSerialized {
    pub max_controllers: usize,
    pub poll_interval_ms: u32,
    pub enable_analog_triggers: bool,
    pub deadzone_inner: f32,
    pub deadzone_outer: f32,
    pub history_size: usize,
}

impl Default for GamepadConfigSerialized {
    fn default() -> Self {
        Self {
            max_controllers: 4,
            poll_interval_ms: 8,
            enable_analog_triggers: true,
            deadzone_inner: 0.05,
            deadzone_outer: 1.0,
            history_size: 2000,
        }
    }
}

/// 游戏手柄管理器
///
/// 核心优化：
/// - 使用固定大小数组避免HashMap的开销
/// - 原子操作替代锁竞争
/// - 环形缓冲区管理历史数据
/// - 通过 trait 接口避免循环依赖
pub struct GamepadManager {
    /// 最大控制器数量
    max_controllers: usize,
    /// 游戏手柄状态数组（无锁设计）
    controllers: [GamepadController; 8], // 支持最多8个手柄
    /// 当前活跃的手柄ID
    active_controller: AtomicU32,
    /// 配置
    config: GamepadConfigSerialized,
    /// XInput 包装器（避免循环依赖）
    xinput: Option<XInputManagerWrapper>,
}

/// 单个游戏手柄控制器状态
#[derive(Debug, Clone)]
pub struct GamepadController {
    /// 控制器ID
    pub id: u32,
    /// 是否连接
    pub is_connected: bool,
    /// 设备信息
    pub device_info: GamepadDeviceInfo,
    /// 当前状态
    pub current_state: GamepadState,
    /// 历史数据（环形缓冲区）
    pub history: RingBuffer<GamepadHistoryPoint>,
    /// 性能统计数据
    pub performance_stats: PerformanceStats,
    /// 方向分类统计
    pub direction_bins: DirectionBins,
}

impl Default for GamepadController {
    fn default() -> Self {
        Self {
            id: 0,
            is_connected: false,
            device_info: GamepadDeviceInfo {
                name: "No Gamepad".to_string(),
                vendor_id: None,
                product_id: None,
                guid: String::new(),
                power_info: PowerInfo {
                    level: PowerLevel::Unknown,
                    is_charging: false,
                },
            },
            current_state: GamepadState {
                axes: [0.0; 4],
                buttons: std::array::from_fn(|_| ButtonState {
                    is_pressed: false,
                    value: 0.0,
                }),
                triggers: [0.0; 2],
                timestamp: 0,
            },
            history: RingBuffer::new(2000),
            performance_stats: PerformanceStats {
                polling_rate_avg: 0.0,
                polling_rate_min: 0.0,
                polling_rate_max: 0.0,
                avg_interval_us: 0.0,
                drop_rate: 0.0,
                avg_error_left: 0.0,
                avg_error_right: 0.0,
            },
            direction_bins: DirectionBins {
                left_joystick: Vec::new(),
                right_joystick: Vec::new(),
            },
        }
    }
}

impl GamepadManager {
    /// 创建新的游戏手柄管理器
    pub fn new(max_controllers: usize) -> Result<Self> {
        if max_controllers == 0 || max_controllers > 8 {
            return Err(anyhow!("最大控制器数量必须在1-8之间"));
        }

        let controllers = [
            GamepadController {
                id: 0,
                ..Default::default()
            },
            GamepadController {
                id: 1,
                ..Default::default()
            },
            GamepadController {
                id: 2,
                ..Default::default()
            },
            GamepadController {
                id: 3,
                ..Default::default()
            },
            GamepadController {
                id: 4,
                ..Default::default()
            },
            GamepadController {
                id: 5,
                ..Default::default()
            },
            GamepadController {
                id: 6,
                ..Default::default()
            },
            GamepadController {
                id: 7,
                ..Default::default()
            },
        ];

        Ok(Self {
            max_controllers,
            controllers,
            active_controller: AtomicU32::new(0),
            config: GamepadConfigSerialized::default(),
            xinput: None, // 延迟初始化
        })
    }

    /// 绑定 XInput 管理器（通过 trait 接口）
    pub fn bind_xinput(
        &mut self,
        xinput_manager: Arc<dyn XInputInterface + Send + Sync>,
    ) -> Result<()> {
        info!("绑定XInput管理器...");

        // 测试初始化
        xinput_manager.initialize().context("XInput初始化失败")?;

        self.xinput = Some(XInputManagerWrapper {
            manager: xinput_manager,
        });

        info!("XInput管理器绑定成功");
        Ok(())
    }

    /// 初始化游戏手柄管理器
    pub fn initialize(&mut self) -> Result<()> {
        log::info!("正在初始化游戏手柄管理器...");

        if self.xinput.is_none() {
            return Err(anyhow!("XInput管理器未绑定"));
        }

        // 扫描已连接的手柄
        self.scan_controllers()?;

        // 设置默认活跃手柄
        if let Some(first_connected) = self.get_first_connected_controller() {
            self.active_controller
                .store(first_connected as u32, Ordering::Relaxed);
        }

        log::info!("游戏手柄管理器初始化完成");
        Ok(())
    }

    /// 扫描连接的控制器
    fn scan_controllers(&mut self) -> Result<()> {
        let xinput = self
            .xinput
            .as_ref()
            .ok_or_else(|| anyhow!("XInput管理器未初始化"))?;

        for i in 0..self.max_controllers {
            let is_connected = xinput.manager.is_controller_connected(i as u32)?;
            self.controllers[i].is_connected = is_connected;

            if is_connected {
                // 获取设备信息
                let device_info = xinput.manager.get_device_info(i as u32)?;
                self.controllers[i].device_info = device_info;

                log::info!("检测到手柄 {}: {}", i, self.controllers[i].device_info.name);
            }
        }

        Ok(())
    }

    /// 获取第一个连接的控制器
    fn get_first_connected_controller(&self) -> Option<usize> {
        for (i, controller) in self.controllers.iter().enumerate() {
            if i >= self.max_controllers {
                break;
            }
            if controller.is_connected {
                return Some(i);
            }
        }
        None
    }

    /// 更新控制器状态
    pub fn update(&mut self) -> Result<()> {
        if self.xinput.is_none() {
            return Err(anyhow!("XInput管理器未初始化"));
        }

        let xinput = self.xinput.as_ref().unwrap();

        // 首先收集需要更新的状态
        let mut state_updates = Vec::new();
        for i in 0..self.max_controllers {
            if self.controllers[i].is_connected {
                let state = xinput.manager.get_controller_state(i as u32)?;
                state_updates.push((i, state));
            }
        }

        // 应用状态更新并记录历史
        for (i, state) in state_updates {
            self.controllers[i].current_state = state;
            self.record_history_point(i)?;
        }

        // 计算性能统计
        self.calculate_performance_stats()?;

        Ok(())
    }

    /// 记录历史数据点
    fn record_history_point(&mut self, controller_idx: usize) -> Result<()> {
        let controller = &self.controllers[controller_idx];

        let history_point = GamepadHistoryPoint {
            timestamp: controller.current_state.timestamp,
            position: (
                controller.current_state.axes[0],
                controller.current_state.axes[1],
                controller.current_state.axes[2],
                controller.current_state.axes[3],
            ),
        };

        self.controllers[controller_idx].history.push(history_point);
        Ok(())
    }

    /// 计算性能统计
    fn calculate_performance_stats(&mut self) -> Result<()> {
        for i in 0..self.max_controllers {
            if self.controllers[i].is_connected && !self.controllers[i].history.is_empty() {
                self.calculate_controller_performance(i)?;
            }
        }

        Ok(())
    }

    /// 计算单个控制器的性能统计
    fn calculate_controller_performance(&mut self, controller_idx: usize) -> Result<()> {
        let history = &mut self.controllers[controller_idx].history;
        let history_points = history.as_slice();

        if history_points.len() < 2 {
            return Ok(());
        }

        let mut intervals = Vec::new();
        for i in 1..history_points.len() {
            let interval = history_points[i].timestamp - history_points[i - 1].timestamp;
            intervals.push(interval as f64);
        }

        if intervals.is_empty() {
            return Ok(());
        }

        // 计算统计值
        let sum: f64 = intervals.iter().sum();
        let avg_interval = sum / intervals.len() as f64;
        let min_interval = intervals.iter().copied().fold(f64::INFINITY, f64::min);
        let max_interval = intervals.iter().copied().fold(f64::NEG_INFINITY, f64::max);

        let avg_interval_us = avg_interval;
        let polling_rate_us = 1_000_000.0 / avg_interval_us; // Hz
        let polling_rate_min_us = 1_000_000.0 / max_interval;
        let polling_rate_max_us = 1_000_000.0 / min_interval;

        // 更新性能统计
        let stats = &mut self.controllers[controller_idx].performance_stats;
        stats.polling_rate_avg = polling_rate_us as f32;
        stats.polling_rate_min = polling_rate_min_us as f32;
        stats.polling_rate_max = polling_rate_max_us as f32;
        stats.avg_interval_us = avg_interval_us;

        Ok(())
    }

    /// 设置活跃控制器
    pub fn set_active_controller(&self, controller_id: u32) -> Result<()> {
        if controller_id >= self.max_controllers as u32 {
            return Err(anyhow!("无效的控制器ID: {}", controller_id));
        }

        if !self.controllers[controller_id as usize].is_connected {
            return Err(anyhow!("控制器 {} 未连接", controller_id));
        }

        self.active_controller
            .store(controller_id, Ordering::Relaxed);
        log::info!("切换到控制器 {}", controller_id);
        Ok(())
    }

    /// 获取活跃控制器
    pub fn get_active_controller(&self) -> Option<&GamepadController> {
        let active_id = self.active_controller.load(Ordering::Relaxed) as usize;
        if active_id < self.max_controllers && self.controllers[active_id].is_connected {
            Some(&self.controllers[active_id])
        } else {
            None
        }
    }

    /// 获取控制器信息
    pub fn get_controller(&self, id: u32) -> Option<&GamepadController> {
        if id >= self.max_controllers as u32 {
            None
        } else if self.controllers[id as usize].is_connected {
            Some(&self.controllers[id as usize])
        } else {
            None
        }
    }

    /// 获取所有已连接的控制器
    pub fn get_connected_controllers(&self) -> Vec<&GamepadController> {
        self.controllers
            .iter()
            .take(self.max_controllers)
            .filter(|c| c.is_connected)
            .collect()
    }

    /// 更新配置
    pub fn update_config(&mut self, new_config: &GamepadConfigSerialized) -> Result<()> {
        self.config = new_config.clone();

        // 更新历史缓冲区大小
        for controller in self.controllers.iter_mut().take(self.max_controllers) {
            if controller.history.max_size != new_config.history_size {
                let mut new_history = RingBuffer::new(new_config.history_size);

                // 迁移现有历史数据
                let existing_data = controller.history.as_slice();
                for point in existing_data
                    .iter()
                    .rev()
                    .take(new_config.history_size)
                    .rev()
                {
                    new_history.push(point.clone());
                }

                controller.history = new_history;
            }
        }

        Ok(())
    }

    /// 估算内存使用量
    pub fn estimate_memory_usage(&self) -> usize {
        let mut total_size = 0;

        for i in 0..self.max_controllers {
            let controller = &self.controllers[i];

            // 控制器基础结构
            total_size += std::mem::size_of::<GamepadController>();

            // 历史数据
            total_size += controller.history.len() * std::mem::size_of::<GamepadHistoryPoint>();

            // 方向分类统计
            total_size += controller.direction_bins.left_joystick.len()
                * std::mem::size_of::<(Direction, f32)>();
            total_size += controller.direction_bins.right_joystick.len()
                * std::mem::size_of::<(Direction, f32)>();
        }

        total_size
    }

    /// 清除指定控制器历史数据
    pub fn clear_history(&mut self, controller_id: u32) -> Result<()> {
        if controller_id >= self.max_controllers as u32 {
            return Err(anyhow!("无效的控制器ID"));
        }

        self.controllers[controller_id as usize].history.clear();
        Ok(())
    }

    /// 清除所有控制器历史数据
    pub fn clear_all_history(&mut self) {
        for controller in self.controllers.iter_mut().take(self.max_controllers) {
            controller.history.clear();
        }
    }

    /// 检查是否已绑定XInput管理器
    pub fn is_xinput_bound(&self) -> bool {
        self.xinput.is_some()
    }
}

impl XInputInterface for XInputManager {
    fn is_controller_connected(&self, controller_id: u32) -> Result<bool> {
        XInputManager::is_controller_connected(self, controller_id)
    }

    fn get_device_info(&self, controller_id: u32) -> Result<GamepadDeviceInfo> {
        XInputManager::get_device_info(self, controller_id)
    }

    fn get_controller_state(&self, controller_id: u32) -> Result<GamepadState> {
        XInputManager::get_controller_state(self, controller_id)
    }

    fn initialize(&self) -> Result<()> {
        XInputManager::initialize(self)
    }
}
