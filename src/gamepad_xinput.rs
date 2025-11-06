//! XInput管理器模块 - 使用windows-rs 0.62.2
//! 
//! 专门为高性能游戏手柄采集设计，优化内存使用和响应速度。

use std::sync::{Arc, Mutex};
use std::collections::HashMap;
use serde::{Deserialize, Serialize};
use anyhow::{Result, anyhow};
use log::info;

#[cfg(feature = "debug_virtual_pad")]
use rand::Rng;

// XInput相关导入 - 使用windows-rs 0.62.2
use windows::{
    Win32::{
        UI::Input::XboxController::{
            XInputGetBatteryInformation, XInputGetState, 
            BATTERY_DEVTYPE, BATTERY_LEVEL_EMPTY,
            BATTERY_LEVEL_LOW, BATTERY_LEVEL_MEDIUM, BATTERY_LEVEL_FULL,
            XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK, 
            XINPUT_GAMEPAD_BUTTON_FLAGS,
            XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, 
            XINPUT_GAMEPAD_DPAD_RIGHT, XINPUT_GAMEPAD_DPAD_UP,
            XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
            XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_RIGHT_THUMB,
            XINPUT_GAMEPAD_START, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y,
            XINPUT_STATE, XUSER_MAX_COUNT,
        },
        Foundation::ERROR_SUCCESS,
    },
};

// 重新导出游戏手柄相关类型，避免循环依赖
// 使用types模块中的类型定义，避免循环依赖
use crate::types::{GamepadState, GamepadDeviceInfo, PowerInfo, PowerLevel, ButtonState, GamepadButton};

/// XInput管理器
pub struct XInputManager {
    /// 控制器状态缓存
    state_cache: Arc<Mutex<HashMap<u32, CachedControllerState>>>,
    /// 上次更新时间
    last_update: Arc<Mutex<std::time::Instant>>,
}

/// 缓存的控制器状态
#[derive(Debug, Clone)]
struct CachedControllerState {
    /// 设备信息
    device_info: GamepadDeviceInfo,
    /// 当前状态
    state: GamepadState,
    /// 是否有效（最后一次更新成功）
    is_valid: bool,
}

/// 模拟控制器类型
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControllerType {
    XInput,
    DirectInput,
    GameInput,
}

/// 按键映射
const BUTTONS_MAP: [(GamepadButton, XINPUT_GAMEPAD_BUTTON_FLAGS); 14] = [
    (GamepadButton::A, XINPUT_GAMEPAD_A),
    (GamepadButton::B, XINPUT_GAMEPAD_B),
    (GamepadButton::X, XINPUT_GAMEPAD_X),
    (GamepadButton::Y, XINPUT_GAMEPAD_Y),
    (GamepadButton::LeftShoulder, XINPUT_GAMEPAD_LEFT_SHOULDER),
    (GamepadButton::RightShoulder, XINPUT_GAMEPAD_RIGHT_SHOULDER),
    (GamepadButton::Back, XINPUT_GAMEPAD_BACK),
    (GamepadButton::Start, XINPUT_GAMEPAD_START),
    (GamepadButton::LeftThumb, XINPUT_GAMEPAD_LEFT_THUMB),
    (GamepadButton::RightThumb, XINPUT_GAMEPAD_RIGHT_THUMB),
    (GamepadButton::DPadUp, XINPUT_GAMEPAD_DPAD_UP),
    (GamepadButton::DPadDown, XINPUT_GAMEPAD_DPAD_DOWN),
    (GamepadButton::DPadLeft, XINPUT_GAMEPAD_DPAD_LEFT),
    (GamepadButton::DPadRight, XINPUT_GAMEPAD_DPAD_RIGHT),
];

impl XInputManager {
    /// 创建新的XInput管理器
    pub fn new() -> Result<Self> {
        info!("正在创建XInput管理器...");
        
        Ok(Self {
            state_cache: Arc::new(Mutex::new(HashMap::new())),
            last_update: Arc::new(Mutex::new(std::time::Instant::now())),
        })
    }
    
    /// 初始化XInput系统
    pub fn initialize(&self) -> Result<()> {
        info!("正在初始化XInput系统...");
        
        // 加载XInput DLL（由系统自动处理）
        // 检查XInput支持
        if !self.check_xinput_support()? {
            return Err(anyhow!("系统不支持XInput"));
        }
        
        // 预扫描所有控制器
        self.scan_all_controllers()?;
        
        info!("XInput系统初始化完成");
        Ok(())
    }
    
    /// 检查XInput支持
    fn check_xinput_support(&self) -> Result<bool> {
        // Windows 10及以上版本默认支持XInput 1.4+
        // Windows 8.1及以上版本支持XInput 1.3+
        // Windows 7默认不支持XInput
        #[cfg(windows)]
        {
            // 简单检查：尝试获取0号控制器的状态
            // 如果返回ERROR_SUCCESS，说明支持XInput
            let mut state = XINPUT_STATE::default();
            let result = unsafe { XInputGetState(0, &mut state) };
            Ok(result == ERROR_SUCCESS.0)
        }
        
        #[cfg(not(windows))]
        {
            warn!("非Windows平台，XInput不可用");
            Ok(false)
        }
    }
    
    /// 扫描所有控制器
    fn scan_all_controllers(&self) -> Result<()> {
        let mut cache = self.state_cache.lock().unwrap();
        
        for i in 0..XUSER_MAX_COUNT {
            if let Ok(state) = self.get_controller_raw_state(i) {
                let device_info = self.extract_device_info(i, &state)?;
                let gamepad_state = self.extract_gamepad_state(&state)?;
                
                cache.insert(i, CachedControllerState {
                    device_info,
                    state: gamepad_state,
                    is_valid: true,
                });
                
                info!("检测到XInput控制器 {}: {}", i, cache.get(&i).unwrap().device_info.name);
            } else {
                // 控制器不可用，移除缓存
                cache.remove(&i);
            }
        }
        
        Ok(())
    }
    
    /// 检查控制器是否连接
    pub fn is_controller_connected(&self, controller_id: u32) -> Result<bool> {
        let mut state = XINPUT_STATE::default();
        let result = unsafe { XInputGetState(controller_id, &mut state) };
        Ok(result == ERROR_SUCCESS.0)
    }
    
    /// 获取设备信息
    pub fn get_device_info(&self, controller_id: u32) -> Result<GamepadDeviceInfo> {
        let state = self.get_controller_raw_state(controller_id)?;
        self.extract_device_info(controller_id, &state)
    }
    
    /// 获取控制器状态
    pub fn get_controller_state(&self, controller_id: u32) -> Result<GamepadState> {
        let state = self.get_controller_raw_state(controller_id)?;
        self.extract_gamepad_state(&state)
    }
    
    /// 获取原始XInput状态
    fn get_controller_raw_state(&self, controller_id: u32) -> Result<XINPUT_STATE> {
        let mut state = XINPUT_STATE::default();
        let result = unsafe { XInputGetState(controller_id, &mut state) };
        
        if result == ERROR_SUCCESS.0 {
            Ok(state)
        } else {
            Err(anyhow!("无法获取控制器 {} 的状态", controller_id))
        }
    }
    
    /// 提取设备信息
    fn extract_device_info(&self, controller_id: u32, state: &XINPUT_STATE) -> Result<GamepadDeviceInfo> {
        let mut battery_info = Default::default();
        unsafe {
            XInputGetBatteryInformation(
                controller_id, 
                BATTERY_DEVTYPE(0u8), 
                &mut battery_info
            );
        }
        
        let power_level = match battery_info.BatteryLevel {
            BATTERY_LEVEL_EMPTY => PowerLevel::Empty,
            BATTERY_LEVEL_LOW => PowerLevel::Low,
            BATTERY_LEVEL_MEDIUM => PowerLevel::Medium,
            BATTERY_LEVEL_FULL => PowerLevel::Full,
            _ => PowerLevel::Unknown,
        };
        
        let power_info = PowerInfo {
            level: power_level,
            is_charging: false, // XInput不提供充电状态信息
        };
        
        let name = format!("XInput Controller {}", controller_id);
        
        Ok(GamepadDeviceInfo {
            name,
            vendor_id: None, // XInput不提供详细的供应商信息
            product_id: None,
            guid: format!("XInput{}", controller_id),
            power_info,
        })
    }
    
    /// 提取游戏手柄状态
    fn extract_gamepad_state(&self, state: &XINPUT_STATE) -> Result<GamepadState> {
        let gamepad = &state.Gamepad;
        
        // 处理轴数据（转换为0.0-1.0范围）
        let left_x = gamepad.sThumbLX as f32 / 32767.0;
        let left_y = -(gamepad.sThumbLY as f32 / 32767.0); // Y轴翻转
        let right_x = gamepad.sThumbRX as f32 / 32767.0;
        let right_y = -(gamepad.sThumbRY as f32 / 32767.0); // Y轴翻转
        
        let axes = [left_x, left_y, right_x, right_y];
        
        // 处理按键状态
        let mut buttons = [ButtonState { is_pressed: false, value: 0.0 }; 16];
        
        // 数字按键
        for (i, (button_type, flag)) in BUTTONS_MAP.iter().enumerate() {
            let is_pressed = gamepad.wButtons.contains(*flag);
            buttons[i] = ButtonState {
                is_pressed,
                value: if is_pressed { 1.0 } else { 0.0 },
            };
        }
        
        // 触发器（模拟）
        let left_trigger = gamepad.bLeftTrigger as f32 / 255.0;
        let right_trigger = gamepad.bRightTrigger as f32 / 255.0;
        
        let triggers = [left_trigger, right_trigger];
        
        // 更新对应的按键值
        if left_trigger > 0.0 {
            buttons[14] = ButtonState { is_pressed: true, value: left_trigger };
        }
        if right_trigger > 0.0 {
            buttons[15] = ButtonState { is_pressed: true, value: right_trigger };
        }
        
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as u64;
        
        Ok(GamepadState {
            axes,
            buttons,
            triggers,
            timestamp,
        })
    }
    
    /// 获取所有连接的控制器ID
    pub fn get_connected_controllers(&self) -> Result<Vec<u32>> {
        let mut connected = Vec::new();
        
        for i in 0..XUSER_MAX_COUNT {
            if self.is_controller_connected(i)? {
                connected.push(i);
            }
        }
        
        Ok(connected)
    }
    
    /// 更新缓存
    pub fn update_cache(&self) -> Result<()> {
        let mut cache = self.state_cache.lock().unwrap();
        let mut last_update = self.last_update.lock().unwrap();
        
        // 更新所有控制器状态
        for i in 0..XUSER_MAX_COUNT {
            match self.get_controller_raw_state(i) {
                Ok(state) => {
                    let device_info = self.extract_device_info(i, &state)?;
                    let gamepad_state = self.extract_gamepad_state(&state)?;
                    
                    cache.insert(i, CachedControllerState {
                        device_info,
                        state: gamepad_state,
                        is_valid: true,
                    });
                }
                Err(_) => {
                    // 控制器不可用，标记为无效但不移除
                    if let Some(cached) = cache.get_mut(&i) {
                        cached.is_valid = false;
                    }
                }
            }
        }
        
        *last_update = std::time::Instant::now();
        Ok(())
    }
    
    /// 从缓存获取控制器状态
    pub fn get_cached_controller_state(&self, controller_id: u32) -> Option<GamepadState> {
        let cache = self.state_cache.lock().unwrap();
        cache.get(&controller_id).and_then(|cached| {
            if cached.is_valid {
                Some(cached.state.clone())
            } else {
                None
            }
        })
    }
    
    /// 获取上次更新时间
    pub fn get_last_update_time(&self) -> std::time::Instant {
        *self.last_update.lock().unwrap()
    }
}

#[cfg(feature = "debug_virtual_pad")]
impl XInputManager {
    /// 创建虚拟调试控制器（仅在debug模式）
    pub fn create_virtual_controller(&self, controller_id: u32) -> Result<()> {
        let mut cache = self.state_cache.lock().unwrap();
        
        let device_info = GamepadDeviceInfo {
            name: format!("Virtual Controller {}", controller_id),
            vendor_id: None,
            product_id: None,
            guid: format!("Virtual{}", controller_id),
            power_info: PowerInfo {
                level: PowerLevel::Full,
                is_charging: true,
            },
        };
        
        let state = self.generate_virtual_state();
        
        cache.insert(controller_id, CachedControllerState {
            device_info,
            state,
            is_valid: true,
        });
        
        info!("已创建虚拟控制器 {}", controller_id);
        Ok(())
    }
    
    /// 生成虚拟状态数据
    fn generate_virtual_state(&self) -> GamepadState {
        use std::f64::consts::PI;
        use std::time::{SystemTime, UNIX_EPOCH};
        
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        
        // 生成圆形轨迹的虚拟摇杆数据
        let angle = time * 2.0 * PI / 5.0; // 5秒一圈
        let radius = 0.8;
        
        let left_x = (angle.cos() * radius) as f32;
        let left_y = (angle.sin() * radius) as f32;
        let right_x = 0.0;
        let right_y = 0.0;
        
        let axes = [left_x, left_y, right_x, right_y];
        
        // 生成随机按键状态
        let mut rng = rand::thread_rng();
        let mut buttons = [ButtonState { is_pressed: false, value: 0.0 }; 16];
        
        // 随机按键
        for i in 0..14 {
            let is_pressed = rng.gen_bool(0.3); // 30%概率按下
            buttons[i] = ButtonState {
                is_pressed,
                value: if is_pressed { 1.0 } else { 0.0 },
            };
        }
        
        // 虚拟触发器
        let trig_value = ((angle.sin() * 0.5 + 0.5) * 255.0) as u8;
        let trig_f32 = trig_value as f32 / 255.0;
        
        buttons[14] = ButtonState { is_pressed: trig_value > 0, value: trig_f32 };
        buttons[15] = ButtonState { is_pressed: trig_value > 0, value: trig_f32 };
        
        let triggers = [trig_f32, trig_f32];
        
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_micros() as u64;
        
        GamepadState {
            axes,
            buttons,
            triggers,
            timestamp,
        }
    }
}