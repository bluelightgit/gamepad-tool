//! UI 模块 - Slint 界面与数据绑定
//!
//! 线程模型：UI 线程只读采集线程发布的共享快照（Arc<RwLock<GamepadManager>>），
//! 16ms 定时器刷新；热插拔通过设备集合 diff 检测；统计/轨迹均在采集线程计算。

use crate::gamepad::{DeviceEntry, GamepadManager};
use crate::core::AppConfig;
use anyhow::Result;
use log::{info, warn};
use slint::{Model, SharedString};
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

slint::include_modules!();

/// UI 状态（被 Timer 闭包捕获，RefCell 提供可变性）
struct UiState {
    manager: Option<Arc<RwLock<GamepadManager>>>,
    /// 热插拔 diff：上次已知设备集合
    known_devices: HashSet<u32>,
    last_tick: Instant,
    tick_count: u64,
    fps: f32,
    /// 配置文件路径（设置持久化）
    config_path: String,
    /// 配置快照（设置回调修改后落盘）
    config: AppConfig,
    /// 震动滑杆值（保留给"测试"按钮结束后恢复）
    vib_left: f32,
    vib_right: f32,
    vib_trigger: f32,
}

impl UiState {
    fn new(
        manager: Option<Arc<RwLock<GamepadManager>>>,
        config_path: String,
        config: AppConfig,
    ) -> Self {
        Self {
            manager,
            known_devices: HashSet::new(),
            last_tick: Instant::now(),
            tick_count: 0,
            fps: 0.0,
            config_path,
            config,
            vib_left: 0.0,
            vib_right: 0.0,
            vib_trigger: 0.0,
        }
    }

    /// 设置持久化：把当前配置快照写入 config.toml
    fn persist(&self) {
        if let Ok(content) = toml::to_string_pretty(&self.config) {
            if let Err(e) = std::fs::write(&self.config_path, content) {
                warn!("保存配置失败: {e}");
            } else {
                info!("配置已保存: {}", self.config_path);
            }
        }
    }

    /// 每 tick 刷新（16ms）
    fn refresh(&mut self, window: &MainWindow) {
        // FPS 统计（UI 更新率）
        self.tick_count += 1;
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_tick).as_secs_f32();
        if elapsed >= 1.0 {
            self.fps = self.tick_count as f32 / elapsed;
            self.tick_count = 0;
            self.last_tick = now;
        }

        if let Some(m) = &self.manager {
            let Ok(manager) = m.read() else { return };

            // 活跃设备有效性（拔出自动切换）
            manager.ensure_active_valid();

            let ids: HashSet<u32> = manager.device_ids().into_iter().collect();
            let has_gamepad = manager.has_devices();
            let active_entry = manager.active_entry();

            // 设备列表 diff（在锁外更新模型，避免借用冲突）
            drop(manager);
            self.sync_gamepad_list(window, &ids);
            window.set_has_gamepad(has_gamepad);

            if let Some(entry) = active_entry {
                Self::update_active_device(window, &entry, self.fps);
                self.sync_vibration(window, &entry);
            } else {
                // 无活跃设备：摇杆归零、轨迹清空
                window.set_left_stick(JoystickPosition { x: 0.0, y: 0.0 });
                window.set_right_stick(JoystickPosition { x: 0.0, y: 0.0 });
                window.set_left_trail(Rc::new(slint::VecModel::<HistoryPoint>::default()).into());
                window.set_right_trail(Rc::new(slint::VecModel::<HistoryPoint>::default()).into());
            }
        }
    }

    /// 热插拔检测：设备集合变化时重建手柄列表模型
    fn sync_gamepad_list(&mut self, window: &MainWindow, ids: &HashSet<u32>) {
        if ids != &self.known_devices {
            self.known_devices = ids.clone();
            let model = slint::VecModel::<GamepadInfo>::default();
            for id in ids.iter() {
                let entry = self
                    .manager
                    .as_ref()
                    .and_then(|m| m.read().ok())
                    .and_then(|g| g.entry(*id));
                if let Some(e) = entry {
                    model.push(GamepadInfo {
                        id: e.descriptor.id as i32,
                        name: e.descriptor.name.clone().into(),
                        is_connected: true,
                        battery_level: e.battery_percent(),
                        wireless: e.descriptor.power.wireless,
                        charging: e.descriptor.power.is_charging,
                    });
                }
            }
            window.set_gamepads(Rc::new(model).into());
            info!("手柄列表更新: {} 台设备", ids.len());
        } else {
            // 设备集合没变，但电池/名称可能变化 → 轻量刷新
            let entries = self
                .manager
                .as_ref()
                .map(|m| m.read().ok())
                .flatten()
                .map(|g| g.entries())
                .unwrap_or_default();
            let model = window.get_gamepads();
            for (i, e) in entries.iter().enumerate() {
                if i < model.row_count() {
                    let updated = GamepadInfo {
                        id: e.descriptor.id as i32,
                        name: e.descriptor.name.clone().into(),
                        is_connected: true,
                        battery_level: e.battery_percent(),
                        wireless: e.descriptor.power.wireless,
                        charging: e.descriptor.power.is_charging,
                    };
                    model.set_row_data(i, updated);
                }
            }
        }
    }

    /// 同步震动能力到 UI（活跃设备；无设备/不支持时禁用滑杆）
    fn sync_vibration(&mut self, window: &MainWindow, entry: &DeviceEntry) {
        let vib = &entry.vibration;
        window.set_vibration_cap_text(SharedString::from(if vib.supported {
            vib.description
        } else {
            "当前设备/后端不支持震动"
        }));
        // 无设备或能力不足时自动归零（防残留震动）
        if !vib.supported && (self.vib_left > 0.0 || self.vib_right > 0.0 || self.vib_trigger > 0.0) {
            self.vib_left = 0.0;
            self.vib_right = 0.0;
            self.vib_trigger = 0.0;
            if let Some(m) = &self.manager {
                if let Ok(gm) = m.read() {
                    gm.set_vibration(0.0, 0.0, 0.0, 0.0);
                }
            }
        }
        window.set_vib_left(vib.left_motor);
        window.set_vib_right(vib.right_motor);
        window.set_vib_trigger(vib.trigger_motors);
        window.set_vib_left_value(self.vib_left);
        window.set_vib_right_value(self.vib_right);
        window.set_vib_trigger_value(self.vib_trigger);
    }

    /// 更新活跃设备的实时数据（摇杆/按钮/轨迹/统计）
    ///
    /// 记录日志关闭时轨迹/统计由 analyzer 冻结（不再变化但保留显示）；
    /// 实时状态（摇杆/按钮）始终更新。
    /// 更新活跃设备的实时数据（摇杆/按钮/轨迹/统计）
    fn update_active_device(window: &MainWindow, entry: &DeviceEntry, fps: f32) {
    let s = &entry.snapshot;

    // 摇杆
    window.set_left_stick(JoystickPosition {
        x: s.axes[0],
        y: s.axes[1],
    });
    window.set_right_stick(JoystickPosition {
        x: s.axes[2],
        y: s.axes[3],
    });

    // 按钮（16 个，索引与 types::ButtonIdx 对齐；LT/RT(14/15) 取分级模拟量）
    let buttons = window.get_buttons();
    for i in 0..16.min(s.buttons.len()) {
        let (pressed, value) = match i {
            14 => (s.triggers[0] > 0.0, s.triggers[0]),
            15 => (s.triggers[1] > 0.0, s.triggers[1]),
            _ => (s.buttons[i].is_pressed, s.buttons[i].value),
        };
        let updated = ButtonStateData {
            is_pressed: pressed,
            value,
            label: buttons.row_data(i).map(|d| d.label.clone()).unwrap_or_default(),
        };
        buttons.set_row_data(i, updated);
    }

    // 轨迹（全量重建，200 点 × 16ms 开销可忽略；记录关闭时 analyzer 冻结不再增长）
    let left = slint::VecModel::<HistoryPoint>::default();
    let right = slint::VecModel::<HistoryPoint>::default();
    for p in &entry.history {
        left.push(HistoryPoint {
            x: p.position.0,
            y: p.position.1,
        });
        right.push(HistoryPoint {
            x: p.position.2,
            y: p.position.3,
        });
    }
    window.set_left_trail(Rc::new(left).into());
    window.set_right_trail(Rc::new(right).into());

    // 性能统计
    let st = &entry.stats;
    let interval = &st.interval;
    // 轮询率：优先显示后端真实报告率（WGI timestamp / XInput packet），
    // 无报告数据（静止）时回退到事件率
    let rate_avg = st.report_hz.or(interval.avg_rate_hz).unwrap_or(0.0) as f32;
    window.set_performance(PerformanceData {
        fps,
        memory_mb: 0.0, // TODO P4: 接入真实内存测量
        rate_avg,
        rate_min: interval.min_rate_hz.unwrap_or(0.0) as f32,
        rate_max: interval.max_rate_hz.unwrap_or(0.0) as f32,
        avg_interval_ms: interval.avg_interval_us.map(|v| v / 1000.0).unwrap_or(0.0) as f32,
        error_l: st.left_circularity.map(|v| v as f32).unwrap_or(-1.0),
        error_r: st.right_circularity.map(|v| v as f32).unwrap_or(-1.0),
        sample_hz: st.data_hz.unwrap_or(0.0) as f32,
        drop_rate: st.drop_rate.map(|v| v as f32).unwrap_or(-1.0),
        coverage_l: st.left_coverage,
        coverage_r: st.right_coverage,
        circle_samples_l: st.left_circle_samples as i32,
        circle_samples_r: st.right_circle_samples as i32,
    });
}
}

/// 主窗口控制器
pub struct MainWindowController {
    window: MainWindow,
    /// 待移交到 UiState 的管理器（bind 后暂存，run 时转移）
    state_for_bind: Option<Arc<RwLock<GamepadManager>>>,
    config_path: String,
    config: AppConfig,
}

impl MainWindowController {
    /// 创建新的主窗口控制器
    pub fn new(
        _width: u32,
        _height: u32,
        config_path: String,
        config: AppConfig,
    ) -> Result<Self> {
        let window =
            MainWindow::new().map_err(|e| anyhow::anyhow!("无法创建 Slint 窗口: {:?}", e))?;

        Ok(Self {
            window,
            state_for_bind: None,
            config_path,
            config,
        })
    }

    /// 设置调试模式（虚拟手柄）
    pub fn set_debug_mode(&self, _debug: bool) {
        // debug 模式已在创建后端时生效（create_backend debug_virtual）
    }

    /// 设置详细日志
    pub fn set_verbose_logging(&self, _verbose: bool) {
        // TODO: 动态日志级别（P4）
    }

    /// 绑定游戏手柄管理器
    pub fn bind_gamepad_manager(&mut self, manager: Arc<RwLock<GamepadManager>>) {
        self.state_for_bind = Some(manager);
        info!("游戏手柄管理器已绑定到 UI");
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

    /// 初始化 UI 数据
    fn initialize_ui_data(&self, state: &UiState) {
        self.window.set_is_initializing(true);
        self.clear_error_state();

        // 手柄列表模型
        self.window
            .set_gamepads(Rc::new(slint::VecModel::<GamepadInfo>::default()).into());

        // 轨迹模型
        self.window
            .set_left_trail(Rc::new(slint::VecModel::<HistoryPoint>::default()).into());
        self.window
            .set_right_trail(Rc::new(slint::VecModel::<HistoryPoint>::default()).into());

        // 性能数据
        self.window.set_performance(PerformanceData {
            fps: 0.0,
            memory_mb: 0.0,
            rate_avg: 0.0,
            rate_min: 0.0,
            rate_max: 0.0,
            avg_interval_ms: 0.0,
            error_l: -1.0,
            error_r: -1.0,
            sample_hz: 0.0,
            drop_rate: -1.0,
            coverage_l: 0.0,
            coverage_r: 0.0,
            circle_samples_l: 0,
            circle_samples_r: 0,
        });

        // 后端名称
        if let Some(m) = &state.manager {
            if let Ok(manager) = m.read() {
                self.window
                    .set_backend_name(SharedString::from(manager.backend_name()));
            }
        }

        // 设置值从 config 同步（持久化生效）
        self.window
            .set_frame_rate(state.config.performance.target_fps as i32);
        self.window.set_log_size(state.config.gamepad.history_size as i32);
        self.window
            .set_inner_deadzone(state.config.gamepad.deadzone_inner);
        self.window
            .set_outer_deadzone(state.config.gamepad.deadzone_outer);

        self.window.set_is_initializing(false);
        info!("UI 数据初始化完成");
    }

    /// 设置 UI 回调
    fn setup_callbacks(&self, state: Rc<RefCell<UiState>>, ticker: Rc<slint::Timer>) {
        // 手柄切换
        self.window.on_switch_gamepad({
            let state = state.clone();
            move |gamepad_id| {
                info!("切换到手柄: {}", gamepad_id);
                if let Some(m) = &state.borrow().manager {
                    if let Ok(gm) = m.read() {
                        gm.set_active(gamepad_id as u32);
                    }
                }
            }
        });

        // 清空历史（全部设备）
        self.window.on_clear_history({
            let state = state.clone();
            move || {
                info!("清空历史");
                if let Some(m) = &state.borrow().manager {
                    if let Ok(gm) = m.read() {
                        gm.clear_all_history();
                    }
                }
            }
        });

        // 运行时切换输入后端（wgi/gilrs/xinput）
        self.window.on_switch_backend({
            let state = state.clone();
            let win = self.window.as_weak();
            move |name| {
                let Some(kind) = crate::backend::BackendKind::parse(&name) else {
                    warn!("未知后端: {name}");
                    return;
                };
                info!("请求切换后端: {kind:?}");
                if let Some(m) = &state.borrow().manager {
                    if let Ok(mut gm) = m.write() {
                        match gm.switch_backend(kind) {
                            Ok(()) => {
                                info!("后端已切换为: {}", gm.backend_name());
                                if let Some(w) = win.upgrade() {
                                    w.set_backend_name(SharedString::from(gm.backend_name()));
                                }
                            }
                            Err(e) => warn!("后端切换失败: {e}"),
                        }
                    }
                }
            }
        });

        // 设置回调（P3：持久化到 config.toml；帧率同时生效重启刷新 timer）
        self.window.on_set_frame_rate({
            let state = state.clone();
            let ticker = ticker.clone();
            move |fps| {
                info!("设置帧率: {}", fps);
                let mut s = state.borrow_mut();
                s.config.performance.target_fps = (fps.clamp(30, 300)) as u32;
                s.persist();
                // 立即生效：按新帧率重启 UI 刷新 timer
                ticker.set_interval(Duration::from_millis(1000 / fps.clamp(30, 300) as u64));
            }
        });
        self.window.on_set_log_size({
            let state = state.clone();
            move |size| {
                info!("设置日志大小: {}", size);
                let mut s = state.borrow_mut();
                s.config.gamepad.history_size = size as usize;
                s.persist();
            }
        });
        self.window.on_set_inner_deadzone({
            let state = state.clone();
            move |v| {
                info!("设置内死区: {:.3}", v);
                let mut s = state.borrow_mut();
                if v < s.config.gamepad.deadzone_outer - 0.01 {
                    s.config.gamepad.deadzone_inner = v;
                    s.persist();
                }
            }
        });
        self.window.on_set_outer_deadzone({
            let state = state.clone();
            move |v| {
                info!("设置外死区: {:.3}", v);
                let mut s = state.borrow_mut();
                if v > s.config.gamepad.deadzone_inner + 0.01 {
                    s.config.gamepad.deadzone_outer = v;
                    s.persist();
                }
            }
        });
        self.window.on_toggle_record_log({
            let state = state.clone();
            move |on| {
                if let Some(m) = &state.borrow().manager {
                    if let Ok(gm) = m.read() {
                        gm.set_record_log(on);
                    }
                }
            }
        });

        // 震动滑块：左/右/扳机（0.0-1.0），拖动即生效
        self.window.on_set_vibration({
            let state = state.clone();
            move |left, right, trigger| {
                let mut s = state.borrow_mut();
                s.vib_left = left;
                s.vib_right = right;
                s.vib_trigger = trigger;
                if let Some(m) = &s.manager {
                    if let Ok(gm) = m.read() {
                        gm.set_vibration(left, right, trigger, trigger);
                    }
                }
            }
        });

        // 震动测试：60% 强度震 1 秒，结束后恢复滑杆值
        self.window.on_vibration_test({
            let state = state.clone();
            move || {
                let (l, r, t) = {
                    let s = state.borrow();
                    (s.vib_left, s.vib_right, s.vib_trigger)
                };
                if let Some(m) = &state.borrow().manager {
                    if let Ok(gm) = m.read() {
                        gm.set_vibration(0.6, 0.6, 0.6, 0.6);
                    }
                }
                let state2 = state.clone();
                slint::Timer::single_shot(Duration::from_secs(1), move || {
                    let mut s = state2.borrow_mut();
                    s.vib_left = l;
                    s.vib_right = r;
                    s.vib_trigger = t;
                    if let Some(m) = &s.manager {
                        if let Ok(gm) = m.read() {
                            gm.set_vibration(l, r, t, t);
                        }
                    }
                });
            }
        });

        // 停止震动（滑杆值保留，不清零）
        self.window.on_vibration_stop({
            let state = state.clone();
            move || {
                if let Some(m) = &state.borrow().manager {
                    if let Ok(gm) = m.read() {
                        gm.set_vibration(0.0, 0.0, 0.0, 0.0);
                    }
                }
            }
        });
    }

    /// 主循环：运行 Slint 事件循环
    pub fn run_with_tool(&mut self) -> Result<()> {
        info!("Slint Gamepad Tool 启动...");

        // 移动 manager 进共享状态
        let state = Rc::new(RefCell::new(UiState::new(
            self.state_for_bind.take(),
            self.config_path.clone(),
            self.config.clone(),
        )));

        self.initialize_ui_data(&state.borrow());

        // UI 刷新定时器（只读快照，不阻塞事件循环）；间隔由 target_fps 决定
        let ticker = Rc::new(slint::Timer::default());
        let ui = self.window.as_weak();
        let state2 = state.clone();
        let ticker2 = ticker.clone();
        let interval = Duration::from_millis(1000 / self.config.performance.target_fps.max(30) as u64);
        ticker.start(slint::TimerMode::Repeated, interval, move || {
            if let Some(window) = ui.upgrade() {
                state2.borrow_mut().refresh(&window);
            }
            let _ = &ticker2; // 保持引用防止提前释放
        });

        self.setup_callbacks(state.clone(), ticker);

        info!("已初始化 Slint UI 事件循环");
        self.window.run()?;
        Ok(())
    }
}

impl Default for MainWindowController {
    fn default() -> Self {
        Self::new(1200, 800, "config.toml".into(), AppConfig::default())
            .expect("无法创建默认窗口")
    }
}
