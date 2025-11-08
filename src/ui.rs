//! UI模块 - Slint用户界面组件和数据绑定

use crate::core::GamepadTool;
use crate::gamepad::{GamepadController, GamepadManager};
use crate::types::GamepadState;
use anyhow::Result;
use log::{info, warn};
use slint::{Model, SharedString};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

// 导入生成的Slint组件
slint::include_modules!();

/// 主窗口控制器
pub struct MainWindowController {
    window: MainWindow,
    gamepad_manager: Option<Rc<RefCell<GamepadManager>>>,
    last_update: Instant,
    update_interval: Duration,
}

impl MainWindowController {
    /// 创建新的主窗口控制器
    pub fn new(_width: u32, _height: u32) -> Result<Self> {
        let window =
            MainWindow::new().map_err(|e| anyhow::anyhow!("无法创建Slint窗口: {:?}", e))?;

        Ok(Self {
            window,
            gamepad_manager: None,
            last_update: Instant::now(),
            update_interval: Duration::from_millis(8), // ~120Hz
        })
    }

    /// 设置调试模式
    pub fn set_debug_mode(&self, _debug: bool) {
        // TODO: 实现调试模式逻辑
    }

    /// 设置详细日志
    pub fn set_verbose_logging(&self, _verbose: bool) {
        // TODO: 实现日志配置
    }

    /// 绑定游戏手柄管理器
    pub fn bind_gamepad_manager(&mut self, manager: Rc<RefCell<GamepadManager>>) {
        self.gamepad_manager = Some(manager);
        info!("游戏手柄管理器已绑定到UI");
    }

    /// Display startup errors inside the Slint UI
    pub fn set_startup_error(&self, message: impl Into<String>) {
        let text = SharedString::from(message.into());
        self.window.set_has_error(true);
        self.window.set_error_message(text);
        self.window.set_is_initializing(false);
    }

    /// Clear any previous error banners
    pub fn clear_error_state(&self) {
        self.window.set_has_error(false);
        self.window.set_error_message(SharedString::from(""));
    }

    /// 初始化UI数据
    fn initialize_ui_data(&self) {
        self.window.set_is_initializing(true);
        self.clear_error_state();

        // 初始化游戏手柄列表
        let gamepads = slint::VecModel::default();

        // 添加4个手柄槽位
        for i in 0..4 {
            gamepads.push(GamepadInfo {
                id: i,
                name: format!("手柄 {}", i).into(),
                is_connected: false,
                battery_level: 0,
            });
        }

        self.window.set_gamepads(Rc::new(gamepads).into());

        // 初始化按钮数据
        let buttons = slint::VecModel::default();
        let button_labels = [
            "A", "B", "X", "Y", "LB", "RB", "LT", "RT", "Back", "Start", "↑", "↓", "←", "→",
        ];

        for label in button_labels.iter() {
            buttons.push(ButtonStateData {
                label: label.to_string().into(),
                is_pressed: false,
                value: 0.0,
            });
        }

        self.window.set_buttons(Rc::new(buttons).into());

        // 初始化性能数据
        self.window.set_performance(PerformanceData {
            fps: 0.0,
            memory_mb: 0.0,
            polling_rate: 0.0,
            latency_ms: 0.0,
        });

        info!("UI数据初始化完成");
    }

    /// 更新UI数据
    fn update_ui_data(&self) -> Result<()> {
        if let Some(manager_ref) = &self.gamepad_manager {
            let manager = manager_ref.borrow();

            // 更新游戏手柄连接状态
            let gamepads = self.window.get_gamepads();
            for i in 0..4 {
                if let Some(controller) = manager.get_controller(i) {
                    if let Some(gamepad_model) = gamepads.row_data(i as usize) {
                        let updated = GamepadInfo {
                            id: i as i32,
                            name: controller.device_info.name.clone().into(),
                            is_connected: controller.is_connected,
                            battery_level: self
                                .get_battery_percentage(&controller.device_info.power_info.level),
                        };
                        gamepads.set_row_data(i as usize, updated);
                    }
                }
            }

            // 更新活跃手柄的数据
            if let Some(active_controller) = manager.get_active_controller() {
                self.update_joystick_data(&active_controller.current_state)?;
                self.update_button_data(&active_controller.current_state)?;
                self.update_performance_data(&active_controller)?;
            }
        }

        Ok(())
    }

    /// 更新摇杆数据
    fn update_joystick_data(&self, state: &GamepadState) -> Result<()> {
        // 左摇杆
        self.window.set_left_stick(JoystickPosition {
            x: state.axes[0],
            y: state.axes[1],
        });

        // 右摇杆
        self.window.set_right_stick(JoystickPosition {
            x: state.axes[2],
            y: state.axes[3],
        });

        Ok(())
    }

    /// 更新按钮数据
    fn update_button_data(&self, state: &GamepadState) -> Result<()> {
        let buttons = self.window.get_buttons();

        // 更新前8个主要按钮
        for i in 0..8.min(state.buttons.len()) {
            if let Some(button_data) = buttons.row_data(i) {
                let updated = ButtonStateData {
                    label: button_data.label.clone(),
                    is_pressed: state.buttons[i].is_pressed,
                    value: state.buttons[i].value,
                };
                buttons.set_row_data(i, updated);
            }
        }

        Ok(())
    }

    /// 更新性能数据
    fn update_performance_data(&self, controller: &GamepadController) -> Result<()> {
        let stats = &controller.performance_stats;

        self.window.set_performance(PerformanceData {
            fps: 120.0,      // TODO: 从实际帧率计算
            memory_mb: 45.0, // TODO: 从实际内存使用计算
            polling_rate: stats.polling_rate_avg,
            latency_ms: (stats.avg_interval_us / 1000.0) as f32,
        });

        Ok(())
    }

    /// 获取电池百分比
    fn get_battery_percentage(&self, level: &crate::types::PowerLevel) -> i32 {
        match level {
            crate::types::PowerLevel::Full => 100,
            crate::types::PowerLevel::Medium => 66,
            crate::types::PowerLevel::Low => 33,
            crate::types::PowerLevel::Empty => 10,
            crate::types::PowerLevel::Unknown => 0,
        }
    }

    /// 设置UI回调
    fn setup_callbacks(&self) {
        let window_weak = self.window.as_weak();

        // 手柄切换回调
        self.window.on_switch_gamepad(move |gamepad_id| {
            info!("切换到手柄: {}", gamepad_id);
            // TODO: 实现手柄切换逻辑
        });
    }

    /// ������ѭ��
    pub fn run_with_tool(&self, mut tool: GamepadTool) -> Result<()> {
        info!("Slint Gamepad Tool ������...");

        // ��ʼ��UI����
        self.initialize_ui_data();

        // ���ûص�
        self.setup_callbacks();
        self.window.set_is_initializing(false);

        let window = self.window.clone_strong();
        let poll_window = window.as_weak();
        let ui_window = window.as_weak();
        let gamepad_manager_for_poll = self.gamepad_manager.clone();
        let gamepad_manager_for_ui = self.gamepad_manager.clone();

        let should_start_updates = self.gamepad_manager.is_some() && !window.get_has_error();

        let timer = slint::Timer::default();
        let ui_timer = slint::Timer::default();

        if should_start_updates {
            let poll_window_clone = poll_window.clone();
            timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(8),
                move || {
                    if let Some(manager_ref) = &gamepad_manager_for_poll {
                        if let Ok(mut manager) = manager_ref.try_borrow_mut() {
                            if let Err(e) = manager.update() {
                                warn!("������Ϸ�ֱ�״̬ʧ��: {}", e);
                                if let Some(handle) = poll_window_clone.upgrade() {
                                    handle.set_has_error(true);
                                    handle.set_error_message(SharedString::from(format!(
                                        "������Ϸ�ֱ�״̬ʧ��: {e}"
                                    )));
                                }
                            }
                        }
                    }

                    tool.update_stats();
                },
            );

            ui_timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(16),
                move || {
                    if let Some(window) = ui_window.upgrade() {
                        if let Some(manager_ref) = &gamepad_manager_for_ui {
                            if let Ok(manager) = manager_ref.try_borrow() {
                                if let Some(active) = manager.get_active_controller() {
                                    window.set_left_stick(JoystickPosition {
                                        x: active.current_state.axes[0],
                                        y: active.current_state.axes[1],
                                    });
                                    window.set_right_stick(JoystickPosition {
                                        x: active.current_state.axes[2],
                                        y: active.current_state.axes[3],
                                    });

                                    let buttons = window.get_buttons();
                                    for i in 0..8.min(active.current_state.buttons.len()) {
                                        if let Some(button_data) = buttons.row_data(i) {
                                            let updated = ButtonStateData {
                                                label: button_data.label.clone(),
                                                is_pressed: active.current_state.buttons[i]
                                                    .is_pressed,
                                                value: active.current_state.buttons[i].value,
                                            };
                                            buttons.set_row_data(i, updated);
                                        }
                                    }

                                    window.set_performance(PerformanceData {
                                        fps: 120.0,
                                        memory_mb: 42.5,
                                        polling_rate: active.performance_stats.polling_rate_avg,
                                        latency_ms: (active.performance_stats.avg_interval_us
                                            / 1000.0)
                                            as f32,
                                    });
                                }
                            }
                        }
                    }
                },
            );
        } else {
            warn!("��ʼ��ʧ�ܣ�����ʵʱ����ѭ��");
        }

        info!("�ѳ�ʼ��Slint UI����");

        window.run()?;

        Ok(())
    }
}

impl Default for MainWindowController {
    fn default() -> Self {
        Self::new(1200, 800).expect("无法创建默认窗口")
    }
}
