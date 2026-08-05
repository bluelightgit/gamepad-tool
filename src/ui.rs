//! UI 模块 - Slint 界面与数据绑定
//!
//! 线程模型：UI 线程只读采集线程发布的共享快照（Arc<RwLock<GamepadManager>>），
//! 16ms 定时器刷新；热插拔通过设备集合 diff 检测；统计/轨迹均在采集线程计算。

use crate::core::AppConfig;
use crate::gamepad::{DeviceEntry, GamepadManager};
use crate::types::{GamepadHistoryPoint, PowerLevel};
use anyhow::Result;
use log::{info, warn};
use slint::{Model, SharedString};
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

slint::include_modules!();

/// 轨迹显示上限；实际模型长度始终跟随用户选择，不会常驻分配上限数量。
const MAX_TRAIL_DOTS: usize = 1000;
const OUTER_SHAPE_BUCKETS: usize = 72;
const OUTER_SHAPE_START_RADIUS: f32 = 0.65;
const OUTER_SHAPE_CENTER_RADIUS: f32 = 0.20;
const OUTER_SHAPE_CENTER_HOLD: Duration = Duration::from_millis(300);
const OUTER_SHAPE_GREEN_MIN: f32 = 0.97;
const OUTER_SHAPE_GREEN_MAX: f32 = 1.03;
const OUTER_SHAPE_DISPLAY_RADIUS: f32 = 1.0;
const UI_STATS_INTERVAL: Duration = Duration::from_millis(100);
const UI_TRAIL_INTERVAL: Duration = Duration::from_millis(33);
const UI_INPUT_INTERVAL: Duration = Duration::from_millis(16);
const UI_SHAPE_INTERVAL: Duration = Duration::from_millis(33);
const UI_DEVICE_LIST_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShapePhase {
    Idle,
    Collecting,
    Finished,
}

struct OuterShapeTracker {
    radii: [Option<f32>; OUTER_SHAPE_BUCKETS],
    phase: ShapePhase,
    centered_since: Option<Instant>,
    previous_sample: Option<(f32, f32)>,
}

impl OuterShapeTracker {
    fn new() -> Self {
        Self {
            radii: [None; OUTER_SHAPE_BUCKETS],
            phase: ShapePhase::Idle,
            centered_since: None,
            previous_sample: None,
        }
    }

    fn reset(&mut self) {
        self.radii.fill(None);
        self.phase = ShapePhase::Idle;
        self.centered_since = None;
        self.previous_sample = None;
    }

    /// 返回轮廓是否发生变化。
    fn update(&mut self, x: f32, y: f32, now: Instant) -> bool {
        let radius = x.hypot(y);
        if self.phase == ShapePhase::Finished && radius >= OUTER_SHAPE_START_RADIUS {
            self.radii.fill(None);
            self.phase = ShapePhase::Collecting;
            self.centered_since = None;
            self.previous_sample = None;
        } else if self.phase == ShapePhase::Idle && radius >= OUTER_SHAPE_START_RADIUS {
            self.phase = ShapePhase::Collecting;
        }

        if self.phase != ShapePhase::Collecting {
            self.previous_sample = None;
            return false;
        }

        if radius <= OUTER_SHAPE_CENTER_RADIUS {
            let since = self.centered_since.get_or_insert(now);
            if now.duration_since(*since) >= OUTER_SHAPE_CENTER_HOLD {
                self.phase = ShapePhase::Finished;
            }
            self.previous_sample = None;
            return false;
        }
        self.centered_since = None;

        if radius < OUTER_SHAPE_START_RADIUS {
            self.previous_sample = None;
            return false;
        }
        let angle = y.atan2(x).rem_euclid(std::f32::consts::TAU);
        let mut changed = false;
        if let Some((previous_angle, previous_radius)) = self.previous_sample {
            let delta = (angle - previous_angle + std::f32::consts::PI)
                .rem_euclid(std::f32::consts::TAU)
                - std::f32::consts::PI;
            // 最多只补相邻 90°：既能覆盖快速扫过的扇区，也不会把瞬时跳变误判成轨迹。
            if delta.abs() <= std::f32::consts::FRAC_PI_2 {
                let bucket_angle = std::f32::consts::TAU / OUTER_SHAPE_BUCKETS as f32;
                let steps = (delta.abs() / bucket_angle).ceil().max(1.0) as usize;
                for step in 1..=steps {
                    let t = step as f32 / steps as f32;
                    let sample_angle =
                        (previous_angle + delta * t).rem_euclid(std::f32::consts::TAU);
                    let sample_radius = previous_radius + (radius - previous_radius) * t;
                    changed |= self.update_bucket(sample_angle, sample_radius);
                }
            } else {
                changed |= self.update_bucket(angle, radius);
            }
        } else {
            changed |= self.update_bucket(angle, radius);
        }
        self.previous_sample = Some((angle, radius));
        changed
    }

    fn update_bucket(&mut self, angle: f32, radius: f32) -> bool {
        let bucket = ((angle / std::f32::consts::TAU * OUTER_SHAPE_BUCKETS as f32) as usize)
            .min(OUTER_SHAPE_BUCKETS - 1);
        let previous = self.radii[bucket].unwrap_or(0.0);
        if radius > previous {
            self.radii[bucket] = Some(radius);
            true
        } else {
            false
        }
    }
}

/// UI 状态（被 Timer 闭包捕获，RefCell 提供可变性）
struct UiState {
    manager: Option<Arc<RwLock<GamepadManager>>>,
    /// 热插拔 diff：上次已知设备集合
    known_devices: HashSet<u32>,
    last_device_list_refresh: Instant,
    /// 首次 UI 回调时才开始计时，避免把窗口/渲染器初始化耗时算进首个 FPS 窗口。
    last_tick: Option<Instant>,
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
    left_trail_token: Option<(usize, u64)>,
    right_trail_token: Option<(usize, u64)>,
    left_shape: OuterShapeTracker,
    right_shape: OuterShapeTracker,
    left_shape_dirty: bool,
    right_shape_dirty: bool,
    last_shape_refresh: Instant,
    active_device_id: Option<u32>,
    last_packet_count: Option<u64>,
    last_input_refresh: Instant,
    last_history_revision: Option<u64>,
    last_trail_refresh: Instant,
    last_stats_refresh: Instant,
    vibration_language: String,
}

impl UiState {
    fn new(
        manager: Option<Arc<RwLock<GamepadManager>>>,
        config_path: String,
        mut config: AppConfig,
    ) -> Self {
        config.gamepad.deadzone_outer = config
            .gamepad
            .deadzone_outer
            .clamp(config.gamepad.deadzone_inner + 0.01, 1.0);
        config.ui.trail_points = config.ui.trail_points.min(MAX_TRAIL_DOTS);
        let target_fps = config.performance.target_fps as f32;
        Self {
            manager,
            known_devices: HashSet::new(),
            last_device_list_refresh: Instant::now() - UI_DEVICE_LIST_INTERVAL,
            last_tick: None,
            tick_count: 0,
            fps: target_fps,
            config_path,
            config,
            vib_left: 0.0,
            vib_right: 0.0,
            vib_trigger: 0.0,
            left_trail_token: None,
            right_trail_token: None,
            left_shape: OuterShapeTracker::new(),
            right_shape: OuterShapeTracker::new(),
            left_shape_dirty: false,
            right_shape_dirty: false,
            last_shape_refresh: Instant::now() - UI_SHAPE_INTERVAL,
            active_device_id: None,
            last_packet_count: None,
            last_input_refresh: Instant::now() - UI_INPUT_INTERVAL,
            last_history_revision: None,
            last_trail_refresh: Instant::now() - UI_TRAIL_INTERVAL,
            last_stats_refresh: Instant::now() - UI_STATS_INTERVAL,
            vibration_language: String::new(),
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
        let now = Instant::now();
        let mut fps_changed = false;
        if let Some(last_tick) = self.last_tick {
            self.tick_count += 1;
            let elapsed = now.duration_since(last_tick).as_secs_f32();
            if elapsed >= 1.0 {
                self.fps = self.tick_count as f32 / elapsed;
                self.tick_count = 0;
                self.last_tick = Some(now);
                fps_changed = true;
            }
        } else {
            self.last_tick = Some(now);
            self.tick_count = 0;
        }

        // FPS 属于 UI 自身指标，即使尚未连接手柄或暂停记录也应独立刷新。
        if fps_changed {
            let mut performance = window.get_performance();
            performance.fps = self.fps;
            window.set_performance(performance);
        }

        if let Some(m) = &self.manager {
            let Ok(manager) = m.read() else { return };

            // 活跃设备有效性（拔出自动切换）
            manager.ensure_active_valid();

            let ids: HashSet<u32> = manager.device_ids().into_iter().collect();
            let has_gamepad = !ids.is_empty();
            let devices_changed = ids != self.known_devices;
            let refresh_device_list = devices_changed
                || now.duration_since(self.last_device_list_refresh) >= UI_DEVICE_LIST_INTERVAL;
            let list_entries = if refresh_device_list {
                manager.entries()
            } else {
                Vec::new()
            };
            let active_entry = manager.active_entry();

            // 设备列表 diff（在锁外更新模型，避免借用冲突）
            drop(manager);
            if refresh_device_list {
                self.sync_gamepad_list(window, &ids, &list_entries);
            }
            if devices_changed {
                self.last_packet_count = None;
                self.last_history_revision = None;
            }
            window.set_has_gamepad(has_gamepad);

            if let Some(entry) = active_entry {
                self.update_active_device(window, &entry);
            } else if self.active_device_id.take().is_some() {
                // 仅在设备从有到无时清空，避免空闲状态持续重建/重绘。
                self.reset_vibration_ui(window);
                window.set_left_stick(JoystickPosition { x: 0.0, y: 0.0 });
                window.set_right_stick(JoystickPosition { x: 0.0, y: 0.0 });
                clear_trail_paths(window);
                self.left_trail_token = None;
                self.right_trail_token = None;
                self.left_shape.reset();
                self.right_shape.reset();
                self.left_shape_dirty = false;
                self.right_shape_dirty = false;
                window.set_trail_ready(false);
                apply_shape_paths(window, true, &self.left_shape);
                apply_shape_paths(window, false, &self.right_shape);
                self.last_packet_count = None;
                self.last_history_revision = None;
            }
        }
    }

    /// 热插拔检测：设备集合变化时重建手柄列表模型
    fn sync_gamepad_list(
        &mut self,
        window: &MainWindow,
        ids: &HashSet<u32>,
        entries: &[DeviceEntry],
    ) {
        let devices_changed = ids != &self.known_devices;
        self.known_devices = ids.clone();
        self.last_device_list_refresh = Instant::now();
        let model = slint::VecModel::<GamepadInfo>::default();
        for e in entries {
            model.push(GamepadInfo {
                id: e.descriptor.id as i32,
                name: e.descriptor.name.clone().into(),
                is_connected: true,
                battery_level: e.battery_percent(),
                battery_text: self.battery_text(e),
                wireless: e.descriptor.power.wireless,
                charging: e.descriptor.power.is_charging,
            });
        }
        window.set_gamepads(Rc::new(model).into());
        if devices_changed {
            info!("手柄列表更新: {} 台设备", ids.len());
        }
    }

    fn battery_text(&self, entry: &DeviceEntry) -> SharedString {
        let power = &entry.descriptor.power;
        if !power.wireless {
            return SharedString::default();
        }
        if let Some(percent) = power.percent {
            return SharedString::from(format!("{}%", percent.min(100)));
        }
        let chinese = self.config.ui.language != "en";
        SharedString::from(match power.level {
            PowerLevel::Empty => {
                if chinese {
                    "空"
                } else {
                    "Empty"
                }
            }
            PowerLevel::Low => {
                if chinese {
                    "低"
                } else {
                    "Low"
                }
            }
            PowerLevel::Medium => {
                if chinese {
                    "中"
                } else {
                    "Medium"
                }
            }
            PowerLevel::Full => {
                if chinese {
                    "满"
                } else {
                    "Full"
                }
            }
            PowerLevel::Unknown => "",
        })
    }

    /// 同步震动能力到 UI（活跃设备；无设备/不支持时禁用滑杆）
    fn sync_vibration(&mut self, window: &MainWindow, entry: &DeviceEntry) {
        let vib = &entry.vibration;
        let unsupported_text = if self.config.ui.language != "en" {
            "当前设备/后端不支持震动"
        } else {
            "Vibration not supported by device/backend"
        };
        let cap_text = if vib.supported {
            if self.config.ui.language != "en" {
                vib.description.to_string()
            } else {
                // 后端能力描述目前为中文静态字符串，英文模式映射
                match vib.description {
                    "XInput：2 马达（无扳机震动）" => {
                        "XInput: 2 motors (no trigger)".to_string()
                    }
                    "WGI：4 马达（左右 + 扳机）" => {
                        "WGI: 4 motors (left/right + triggers)".to_string()
                    }
                    "gilrs：2 马达（强/弱，无扳机震动）" => {
                        "gilrs: 2 motors (strong/weak, no trigger)".to_string()
                    }
                    d => d.to_string(),
                }
            }
        } else {
            unsupported_text.to_string()
        };
        window.set_vibration_cap_text(SharedString::from(cap_text));
        // 无设备或能力不足时自动归零（防残留震动）
        if !vib.supported && (self.vib_left > 0.0 || self.vib_right > 0.0 || self.vib_trigger > 0.0)
        {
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

    fn reset_vibration_ui(&mut self, window: &MainWindow) {
        self.vib_left = 0.0;
        self.vib_right = 0.0;
        self.vib_trigger = 0.0;
        window.set_vib_left(false);
        window.set_vib_right(false);
        window.set_vib_trigger(false);
        window.set_vib_left_value(0.0);
        window.set_vib_right_value(0.0);
        window.set_vib_trigger_value(0.0);
    }

    /// 更新活跃设备的实时数据（摇杆/按钮/轨迹/统计）
    ///
    /// 记录日志关闭时轨迹/统计由 analyzer 冻结（不再变化但保留显示）；
    /// 实时状态（摇杆/按钮）始终更新。
    fn update_active_device(&mut self, window: &MainWindow, entry: &DeviceEntry) {
        let device_id = entry.descriptor.id;
        let device_changed = self.active_device_id != Some(device_id);
        if device_changed {
            self.active_device_id = Some(device_id);
            window.set_active_gamepad_id(device_id as i32);
            self.last_packet_count = None;
            self.last_history_revision = None;
            window.set_trail_ready(false);
            clear_trail_paths(window);
            self.left_trail_token = None;
            self.right_trail_token = None;
            self.left_shape.reset();
            self.right_shape.reset();
            self.left_shape_dirty = false;
            self.right_shape_dirty = false;
            apply_shape_paths(window, true, &self.left_shape);
            apply_shape_paths(window, false, &self.right_shape);
        }

        let language_changed = self.vibration_language != self.config.ui.language;
        if device_changed || language_changed {
            self.sync_vibration(window, entry);
            self.vibration_language.clone_from(&self.config.ui.language);
        }

        let s = &entry.snapshot;
        let now = Instant::now();
        if window.get_show_shape_area() {
            self.left_shape_dirty |= self.left_shape.update(s.axes[0], s.axes[1], now);
            self.right_shape_dirty |= self.right_shape.update(s.axes[2], s.axes[3], now);
        } else {
            // 关闭扇区时不继续累积桶状态；切回时从当前输入重新开始。
            self.left_shape_dirty = false;
            self.right_shape_dirty = false;
        }
        if (self.left_shape_dirty || self.right_shape_dirty)
            && now.duration_since(self.last_shape_refresh) >= UI_SHAPE_INTERVAL
        {
            if self.left_shape_dirty {
                apply_shape_paths(window, true, &self.left_shape);
                self.left_shape_dirty = false;
            }
            if self.right_shape_dirty {
                apply_shape_paths(window, false, &self.right_shape);
                self.right_shape_dirty = false;
            }
            self.last_shape_refresh = now;
        }
        if self.last_packet_count != Some(s.packet_count)
            && (device_changed || now.duration_since(self.last_input_refresh) >= UI_INPUT_INTERVAL)
        {
            // 实时摇杆与按钮只在输入快照变化时写入 Slint property。
            window.set_left_stick(JoystickPosition {
                x: s.axes[0],
                y: s.axes[1],
            });
            window.set_right_stick(JoystickPosition {
                x: s.axes[2],
                y: s.axes[3],
            });

            let buttons = window.get_buttons();
            for i in 0..16.min(s.buttons.len()) {
                let (pressed, value) = match i {
                    14 => (s.triggers[0] > 0.0, s.triggers[0]),
                    15 => (s.triggers[1] > 0.0, s.triggers[1]),
                    _ => (s.buttons[i].is_pressed, s.buttons[i].value),
                };
                let Some(current) = buttons.row_data(i) else {
                    continue;
                };
                if current.is_pressed != pressed || current.value.to_bits() != value.to_bits() {
                    buttons.set_row_data(
                        i,
                        ButtonStateData {
                            is_pressed: pressed,
                            value,
                            label: current.label,
                        },
                    );
                }
            }
            self.last_packet_count = Some(s.packet_count);
            self.last_input_refresh = now;
        }

        let has_history = !entry.left_history.is_empty() || !entry.right_history.is_empty();
        if !window.get_show_trail() {
            // 关闭显示时不读取历史、不更新模型；重新开启前保持隐藏。
            if window.get_trail_ready() {
                window.set_trail_ready(false);
            }
            self.last_history_revision = Some(entry.history_revision);
        } else if !window.get_trail_ready() {
            // 开启后等待清空历史之后的第一批新点，避免旧模型数据闪现。
            if has_history
                && self.last_history_revision != Some(entry.history_revision)
                && now.duration_since(self.last_trail_refresh) >= UI_TRAIL_INTERVAL
            {
                self.refresh_trail_paths(window, entry);
                window.set_trail_ready(true);
                self.last_history_revision = Some(entry.history_revision);
                self.last_trail_refresh = now;
            } else if !has_history {
                self.last_history_revision = Some(entry.history_revision);
            }
        } else if self.last_history_revision != Some(entry.history_revision)
            && now.duration_since(self.last_trail_refresh) >= UI_TRAIL_INTERVAL
        {
            self.refresh_trail_paths(window, entry);
            self.last_history_revision = Some(entry.history_revision);
            self.last_trail_refresh = now;
        }

        if device_changed || now.duration_since(self.last_stats_refresh) >= UI_STATS_INTERVAL {
            let st = &entry.stats;
            let interval = &st.interval;
            let rate_avg = st.report_hz.or(interval.avg_rate_hz).unwrap_or(0.0) as f32;
            window.set_performance(PerformanceData {
                fps: self.fps,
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
                raw_report_hz: st.raw_report_hz.unwrap_or(0.0) as f32,
            });
            self.last_stats_refresh = now;
        }
    }

    fn refresh_trail_paths(&mut self, window: &MainWindow, entry: &DeviceEntry) {
        let limit = self.config.ui.trail_points.min(MAX_TRAIL_DOTS);
        let left_token = trail_token(entry.left_history.as_ref(), limit);
        if self.left_trail_token != Some(left_token) {
            apply_trail_paths(window, true, entry.left_history.as_ref(), limit);
            self.left_trail_token = Some(left_token);
        }
        let right_token = trail_token(entry.right_history.as_ref(), limit);
        if self.right_trail_token != Some(right_token) {
            apply_trail_paths(window, false, entry.right_history.as_ref(), limit);
            self.right_trail_token = Some(right_token);
        }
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
    pub fn new(width: u32, height: u32, config_path: String, config: AppConfig) -> Result<Self> {
        let window =
            MainWindow::new().map_err(|e| anyhow::anyhow!("无法创建 Slint 窗口: {:?}", e))?;

        // Slint 的窗口尺寸使用逻辑像素；由 winit 按显示器缩放比例转换为物理像素。
        let scale = window.window().scale_factor();
        info!("窗口 scale factor: {scale}");
        window.window().set_size(slint::LogicalSize::new(
            width.clamp(760, 3840) as f32,
            height.clamp(620, 2160) as f32,
        ));
        // 避免 Windows 在高缩放显示器上沿用过低的级联窗口坐标，导致底部落到工作区外。
        window
            .window()
            .set_position(slint::LogicalPosition::new(32.0, 24.0));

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

        // 轨迹使用少量 Path，初始保持空白。
        clear_trail_paths(&self.window);

        // 性能数据
        self.window.set_performance(PerformanceData {
            // 首秒尚无完整测量窗口，先显示目标刷新率，随后由实测值替换。
            fps: state.config.performance.target_fps as f32,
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
            raw_report_hz: 0.0,
        });

        // 后端名称
        if let Some(m) = &state.manager {
            if let Ok(manager) = m.read() {
                self.window
                    .set_backend_name(SharedString::from(manager.backend_name()));
                self.window.set_record_log(manager.record_log());
            }
        }

        // 主题与语言（从 config 读入）
        apply_theme(&self.window, state.config.ui.theme != "light");
        apply_i18n(&self.window, &state.config.ui.language);
        self.window
            .set_theme_is_dark(state.config.ui.theme != "light");
        self.window
            .set_language(SharedString::from(state.config.ui.language.clone()));

        // 设置值从 config 同步（持久化生效）
        self.window
            .set_frame_rate(state.config.performance.target_fps as i32);
        self.window
            .set_log_size(state.config.gamepad.history_size as i32);
        self.window
            .set_trail_points(state.config.ui.trail_points.min(MAX_TRAIL_DOTS) as i32);
        self.window.set_show_trail(state.config.ui.show_trail);
        self.window.set_trail_ready(false);
        self.window
            .set_show_shape_area(state.config.ui.show_shape_area);
        self.window
            .set_inner_deadzone(state.config.gamepad.deadzone_inner);
        self.window
            .set_outer_deadzone(state.config.gamepad.deadzone_outer);

        self.window.set_is_initializing(false);
        info!("窗口尺寸: {:?}", self.window.window().size());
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
                ticker.set_interval(ui_refresh_interval(fps));
            }
        });
        self.window.on_set_log_size({
            let state = state.clone();
            move |size| {
                info!("设置日志大小: {}", size);
                let mut s = state.borrow_mut();
                s.config.gamepad.history_size = (size as usize).clamp(100, 8000);
                if let Some(m) = &s.manager {
                    if let Ok(gm) = m.read() {
                        gm.set_history_size(s.config.gamepad.history_size);
                    }
                }
                s.persist();
            }
        });
        self.window.on_set_trail_points({
            let state = state.clone();
            let win = self.window.as_weak();
            move |count| {
                let mut s = state.borrow_mut();
                let trail_points = (count.max(0) as usize).min(MAX_TRAIL_DOTS);
                if s.config.ui.trail_points == trail_points {
                    return;
                }
                s.config.ui.trail_points = trail_points;
                s.left_trail_token = None;
                s.right_trail_token = None;
                s.last_history_revision = None;
                if let Some(w) = win.upgrade() {
                    clear_trail_paths(&w);
                    w.set_trail_ready(false);
                }
                s.persist();
            }
        });
        self.window.on_set_show_trail({
            let state = state.clone();
            let win = self.window.as_weak();
            move |enabled| {
                let mut s = state.borrow_mut();
                if s.config.ui.show_trail != enabled {
                    s.config.ui.show_trail = enabled;
                    s.persist();
                }
                if let Some(w) = win.upgrade() {
                    // 关闭和重新开启都先隐藏，等采集线程发布新历史后再显示。
                    clear_trail_paths(&w);
                    w.set_trail_ready(false);
                }
                s.left_trail_token = None;
                s.right_trail_token = None;
                s.last_history_revision = None;
                if let Some(m) = &s.manager {
                    if let Ok(gm) = m.read() {
                        gm.set_trail_recording(enabled);
                    }
                }
            }
        });
        self.window.on_set_show_shape_area({
            let state = state.clone();
            let win = self.window.as_weak();
            move |enabled| {
                let mut s = state.borrow_mut();
                if s.config.ui.show_shape_area != enabled {
                    s.config.ui.show_shape_area = enabled;
                    s.persist();
                }
                if !enabled {
                    s.left_shape.reset();
                    s.right_shape.reset();
                    s.left_shape_dirty = false;
                    s.right_shape_dirty = false;
                    if let Some(w) = win.upgrade() {
                        apply_shape_paths(&w, true, &s.left_shape);
                        apply_shape_paths(&w, false, &s.right_shape);
                    }
                }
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
                    s.config.gamepad.deadzone_outer = v.min(1.0);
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

        // 主题切换（持久化 + 立即生效）
        self.window.on_set_theme({
            let state = state.clone();
            let window = self.window.as_weak();
            move |theme: SharedString| {
                let dark = theme != "light";
                if let Some(w) = window.upgrade() {
                    w.set_theme_is_dark(dark);
                    apply_theme(&w, dark);
                }
                let mut s = state.borrow_mut();
                s.config.ui.theme = if dark { "dark" } else { "light" }.to_string();
                s.persist();
                info!("主题切换: {}", s.config.ui.theme);
            }
        });

        // 语言切换（持久化 + 立即生效）
        self.window.on_set_language({
            let state = state.clone();
            let window = self.window.as_weak();
            move |lang: SharedString| {
                let lang = if lang == "en" { "en" } else { "zh" }.to_string();
                if let Some(w) = window.upgrade() {
                    w.set_language(SharedString::from(lang.clone()));
                    apply_i18n(&w, &lang);
                }
                let mut s = state.borrow_mut();
                s.config.ui.language = lang;
                s.persist();
                info!("语言切换: {}", s.config.ui.language);
            }
        });
    }

    /// 主循环：运行 Slint 事件循环
    pub fn run_with_tool(&mut self) -> Result<()> {
        info!("Gamepad Tool 启动...");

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
        let interval = ui_refresh_interval(self.config.performance.target_fps as i32);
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
        Self::new(1200, 800, "config.toml".into(), AppConfig::default()).expect("无法创建默认窗口")
    }
}
/// 应用主题色（暗/亮两套）
fn apply_theme(window: &MainWindow, dark: bool) {
    // (primary, success, warning, danger, background, surface, surface2, text, text2, border)
    let c = if dark {
        (
            slint::Color::from_rgb_u8(0x25, 0x63, 0xeb),
            slint::Color::from_rgb_u8(0x10, 0xb9, 0x81),
            slint::Color::from_rgb_u8(0xf5, 0x9e, 0x0b),
            slint::Color::from_rgb_u8(0xef, 0x44, 0x44),
            slint::Color::from_rgb_u8(0x1e, 0x1e, 0x1e),
            slint::Color::from_rgb_u8(0x2d, 0x2d, 0x2d),
            slint::Color::from_rgb_u8(0x3d, 0x3d, 0x3d),
            slint::Color::from_rgb_u8(0xff, 0xff, 0xff),
            slint::Color::from_rgb_u8(0xb3, 0xc0, 0xd2),
            slint::Color::from_rgb_u8(0x55, 0x55, 0x55),
        )
    } else {
        (
            slint::Color::from_rgb_u8(0x25, 0x63, 0xeb),
            slint::Color::from_rgb_u8(0x05, 0x96, 0x69),
            slint::Color::from_rgb_u8(0xd9, 0x77, 0x06),
            slint::Color::from_rgb_u8(0xdc, 0x26, 0x26),
            slint::Color::from_rgb_u8(0xf1, 0xf3, 0xf6),
            slint::Color::from_rgb_u8(0xff, 0xff, 0xff),
            slint::Color::from_rgb_u8(0xe8, 0xec, 0xf2),
            slint::Color::from_rgb_u8(0x1f, 0x29, 0x37),
            slint::Color::from_rgb_u8(0x52, 0x5d, 0x6d),
            slint::Color::from_rgb_u8(0xcb, 0xd5, 0xe1),
        )
    };
    let theme = window.global::<Theme>();
    theme.set_is_dark(dark);
    // 设置面板控件已全部自绘（SegButton/ThemeSlider 用 Theme 颜色），
    // 不再依赖 std-widgets palette
    theme.set_primary(c.0);
    theme.set_success(c.1);
    theme.set_warning(c.2);
    theme.set_danger(c.3);
    theme.set_background(c.4);
    theme.set_surface(c.5);
    theme.set_surface2(c.6);
    theme.set_text(c.7);
    theme.set_text2(c.8);
    theme.set_border(c.9);
    apply_icons(window, dark);
}

fn ui_refresh_interval(fps: i32) -> Duration {
    Duration::from_secs_f64(1.0 / f64::from(fps.clamp(30, 300)))
}

fn trail_token(points: &[GamepadHistoryPoint], limit: usize) -> (usize, u64) {
    let visible = points.len().min(limit);
    let last_timestamp = points.last().map(|point| point.timestamp).unwrap_or(0);
    (visible, last_timestamp)
}

/// 将最多 1000 个轨迹点合并为旧/中/新三个点状 Path，避免创建同等数量的 UI 节点。
fn trail_paths(points: &[GamepadHistoryPoint], limit: usize) -> [SharedString; 3] {
    use std::fmt::Write;

    let limit = limit.min(MAX_TRAIL_DOTS);
    let start = points.len().saturating_sub(limit);
    let visible = &points[start..];
    let mut paths = [String::new(), String::new(), String::new()];
    if visible.is_empty() {
        return paths.map(SharedString::from);
    }

    for (index, point) in visible.iter().enumerate() {
        let tier = (index * 3 / visible.len()).min(2);
        let x = 500.0 + point.position.0 * 500.0;
        let y = 500.0 - point.position.1 * 500.0;
        // 每个采样点都是互不相连的极短线段；round line-cap 将其绘制成圆点。
        // 不直接连接相邻点，避免快速移动时将输入噪声放大成锯齿折线。
        let _ = write!(paths[tier], "M {x:.1} {y:.1} L {:.1} {y:.1} ", x + 0.1);
    }
    paths.map(SharedString::from)
}

fn apply_trail_paths(
    window: &MainWindow,
    left: bool,
    points: &[GamepadHistoryPoint],
    limit: usize,
) {
    let [old, mid, new] = trail_paths(points, limit);
    if left {
        window.set_left_trail_old(old);
        window.set_left_trail_mid(mid);
        window.set_left_trail_new(new);
    } else {
        window.set_right_trail_old(old);
        window.set_right_trail_mid(mid);
        window.set_right_trail_new(new);
    }
}

fn clear_trail_paths(window: &MainWindow) {
    window.set_left_trail_old(SharedString::default());
    window.set_left_trail_mid(SharedString::default());
    window.set_left_trail_new(SharedString::default());
    window.set_right_trail_old(SharedString::default());
    window.set_right_trail_mid(SharedString::default());
    window.set_right_trail_new(SharedString::default());
}

/// 按桶状态生成蓝（圆内）、绿（圆上）、红（圆外）的轮廓线和扇形填充。
fn shape_paths(shape: &OuterShapeTracker) -> [SharedString; 6] {
    use std::fmt::Write;

    let mut lines = [String::new(), String::new(), String::new()];
    let mut areas = [String::new(), String::new(), String::new()];
    let statuses: [Option<usize>; OUTER_SHAPE_BUCKETS] = std::array::from_fn(|index| {
        shape.radii[index].map(|radius| {
            if radius < OUTER_SHAPE_GREEN_MIN {
                0
            } else if radius <= OUTER_SHAPE_GREEN_MAX {
                1
            } else {
                2
            }
        })
    });
    let point = |angle: f32, radius: f32| {
        let x = angle.cos() * radius;
        let y = angle.sin() * radius;
        (
            (x / OUTER_SHAPE_DISPLAY_RADIUS + 1.0) * 500.0,
            (1.0 - y / OUTER_SHAPE_DISPLAY_RADIUS) * 500.0,
        )
    };
    let bucket_angle = std::f32::consts::TAU / OUTER_SHAPE_BUCKETS as f32;
    let half_bucket = bucket_angle / 2.0;
    for status in 0..3 {
        let mut index = 0;
        while index < OUTER_SHAPE_BUCKETS {
            if statuses[index] != Some(status) {
                index += 1;
                continue;
            }
            let start = index;
            while index + 1 < OUTER_SHAPE_BUCKETS && statuses[index + 1] == Some(status) {
                index += 1;
            }
            let end = index;
            let start_angle = bucket_angle * start as f32 - half_bucket;
            let (start_x, start_y) = point(start_angle, shape.radii[start].unwrap_or(0.0));
            let _ = write!(areas[status], "M 500 500 L {start_x:.1} {start_y:.1} ");
            let _ = write!(lines[status], "M {start_x:.1} {start_y:.1} ");
            for bucket in start..=end {
                let end_angle = bucket_angle * bucket as f32 + half_bucket;
                let (end_x, end_y) = point(end_angle, shape.radii[bucket].unwrap_or(0.0));
                let _ = write!(areas[status], "L {end_x:.1} {end_y:.1} ");
                let _ = write!(lines[status], "L {end_x:.1} {end_y:.1} ");
            }
            areas[status].push_str("Z ");
            if start == 0 && end == OUTER_SHAPE_BUCKETS - 1 {
                lines[status].push_str("Z ");
            }
            index += 1;
        }
    }
    [
        lines[0].clone().into(),
        lines[1].clone().into(),
        lines[2].clone().into(),
        areas[0].clone().into(),
        areas[1].clone().into(),
        areas[2].clone().into(),
    ]
}

fn apply_shape_paths(window: &MainWindow, left: bool, shape: &OuterShapeTracker) {
    let [blue, green, red, blue_area, green_area, red_area] = shape_paths(shape);
    if left {
        window.set_left_shape_blue(blue);
        window.set_left_shape_green(green);
        window.set_left_shape_red(red);
        window.set_left_shape_blue_area(blue_area);
        window.set_left_shape_green_area(green_area);
        window.set_left_shape_red_area(red_area);
    } else {
        window.set_right_shape_blue(blue);
        window.set_right_shape_green(green);
        window.set_right_shape_red(red);
        window.set_right_shape_blue_area(blue_area);
        window.set_right_shape_green_area(green_area);
        window.set_right_shape_red_area(red_area);
    }
}

/// 应用界面语言（中/英两套文案）
fn apply_i18n(window: &MainWindow, lang: &str) {
    let i18n = window.global::<I18n>();
    let zh = lang != "en";
    let t = |a: &str, b: &str| -> SharedString {
        if zh {
            a.into()
        } else {
            b.into()
        }
    };
    i18n.set_app_title(t("Gamepad Tool", "Gamepad Tool"));
    i18n.set_init_banner(t("正在初始化手柄系统...", "Initializing gamepad system..."));
    i18n.set_no_gamepad_banner(t(
        "未检测到手柄 - 请连接手柄，或检查输入后端",
        "No gamepad detected - connect one or check the input backend",
    ));
    i18n.set_gamepad_id(t("手柄", "Pad"));
    i18n.set_wireless(t("无线", "Wireless"));
    i18n.set_wired(t("有线", "Wired"));
    i18n.set_vib_title(t("震动测试", "Vibration Test"));
    i18n.set_vib_unsupported(t(
        "当前设备/后端不支持震动",
        "Vibration not supported by device/backend",
    ));
    i18n.set_vib_left(t("左马达", "Left Motor"));
    i18n.set_vib_right(t("右马达", "Right Motor"));
    i18n.set_vib_trigger(t("扳机马达", "Trigger Motors"));
    i18n.set_vib_test(t("测试 1 秒", "Test 1s"));
    i18n.set_vib_stop(t("停止", "Stop"));
    i18n.set_stat_rate_avg(t("轮询率 (Avg)", "Poll Rate (Avg)"));
    i18n.set_stat_rate_min(t("轮询率 (Min)", "Poll Rate (Min)"));
    i18n.set_stat_rate_max(t("轮询率 (Max)", "Poll Rate (Max)"));
    i18n.set_stat_interval(t("平均间隔", "Avg Interval"));
    i18n.set_stat_circle_l(t("圆度误差 L", "Circle Error L"));
    i18n.set_stat_circle_r(t("圆度误差 R", "Circle Error R"));
    i18n.set_stat_data_rate(t("数据率", "Data Rate"));
    i18n.set_stat_coverage(t("覆盖 L/R", "Coverage L/R"));
    i18n.set_stat_drop(t("丢帧率", "Drop Rate"));
    i18n.set_stat_samples_l(t("圆度样本 L", "Circle Samples L"));
    i18n.set_stat_samples_r(t("圆度样本 R", "Circle Samples R"));
    i18n.set_stat_raw_rate(t("原始报告率", "Raw Report Rate"));
    i18n.set_clear_history(t("清空历史", "Clear History"));
    i18n.set_record_on(t("记录中", "Recording"));
    i18n.set_record_off(t("暂停记录", "Paused"));
    i18n.set_set_backend(t(
        "输入后端（切换后自动重启采集）",
        "Input backend (restarts collector)",
    ));
    i18n.set_set_frame_rate(t("帧率", "Frame Rate"));
    i18n.set_set_log_size(t("日志大小", "Log Size"));
    i18n.set_set_trail_points(t("轨迹点数: ", "Trail Points: "));
    i18n.set_toggle_shape_area(t("扇区", "Area"));
    i18n.set_toggle_trail(t("轨迹", "Trail"));
    i18n.set_set_inner_dz(t("内死区: ", "Inner Deadzone: "));
    i18n.set_set_outer_dz(t("外死区: ", "Outer Deadzone: "));
    i18n.set_set_language(t("语言 / Language", "语言 / Language"));
    i18n.set_set_theme(t("主题 / Theme", "主题 / Theme"));
    i18n.set_theme_dark(t("暗色", "Dark"));
    i18n.set_theme_light(t("亮色", "Light"));
    i18n.set_lang_zh(t("中文", "中文"));
    i18n.set_lang_en(t("English", "English"));
    i18n.set_btn_wgi(t("WGI 直连", "WGI Direct"));
    i18n.set_btn_gilrs(t("gilrs (SDL)", "gilrs (SDL)"));
    i18n.set_btn_xinput(t("XInput", "XInput"));
}

const GAMEPAD_BODY: &str = r#"<line x1="6" x2="10" y1="11" y2="11" /> <line x1="8" x2="8" y1="9" y2="13" /> <line x1="15" x2="15.01" y1="12" y2="12" /> <line x1="18" x2="18.01" y1="10" y2="10" /> <path d="M17.32 5H6.68a4 4 0 0 0-3.978 3.59c-.006.052-.01.101-.017.152C2.604 9.416 2 14.456 2 16a3 3 0 0 0 3 3c1 0 1.5-.5 2-1l1.414-1.414A2 2 0 0 1 9.828 16h4.344a2 2 0 0 1 1.414.586L17 18c.5.5 1 1 2 1a3 3 0 0 0 3-3c0-1.545-.604-6.584-.685-7.258-.007-.05-.011-.1-.017-.151A4 4 0 0 0 17.32 5z" />"#;
const SETTINGS_BODY: &str = r#"<path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z" /> <circle cx="12" cy="12" r="3" />"#;
const TRASH_BODY: &str = r#"<path d="M3 6h18" /> <path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6" /> <path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2" /> <line x1="10" x2="10" y1="11" y2="17" /> <line x1="14" x2="14" y1="11" y2="17" />"#;
const ZAP_BODY: &str = r#"<path d="M4 14a1 1 0 0 1-.78-1.63l9.9-10.2a.5.5 0 0 1 .86.46l-1.92 6.02A1 1 0 0 0 13 10h7a1 1 0 0 1 .78 1.63l-9.9 10.2a.5.5 0 0 1-.86-.46l1.92-6.02A1 1 0 0 0 11 14z" />"#;
const SQUARE_BODY: &str = r#"<rect width="18" height="18" x="3" y="3" rx="2" />"#;
const CIRCLE_BODY: &str = r#"<circle cx="12" cy="12" r="10" />"#;
const WIFI_BODY: &str = r#"<path d="M12 20h.01" /> <path d="M2 8.82a15 15 0 0 1 20 0" /> <path d="M5 12.859a10 10 0 0 1 14 0" /> <path d="M8.5 16.429a5 5 0 0 1 7 0" />"#;
const PLUG_BODY: &str = r#"<path d="M12 22v-5" /> <path d="M9 8V2" /> <path d="M15 8V2" /> <path d="M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z" />"#;
const MOON_BODY: &str = r#"<path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z" />"#;
const SUN_BODY: &str = r#"<circle cx="12" cy="12" r="4" /> <path d="M12 2v2" /> <path d="M12 20v2" /> <path d="m4.93 4.93 1.41 1.41" /> <path d="m17.66 17.66 1.41 1.41" /> <path d="M2 12h2" /> <path d="M20 12h2" /> <path d="m6.34 17.66-1.41 1.41" /> <path d="m19.07 4.93-1.41 1.41" />"#;
const BATTERY_BODY: &str = r#"<path d="M15 7h1a2 2 0 0 1 2 2v6a2 2 0 0 1-2 2h-2" /> <path d="M6 7H4a2 2 0 0 0-2 2v6a2 2 0 0 0 2 2h1" /> <path d="m11 7-3 5h4l-3 5" /> <line x1="22" x2="22" y1="11" y2="13" />"#;

// ---- lucide 图标（MIT 许可，lucide.dev） ----
/// 生成 24x24 线性图标 image（描边色随主题）
fn icon_image(body: &str, color: &str) -> slint::Image {
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="{}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{}</svg>"#,
        color, body
    );
    slint::Image::load_from_svg_data(svg.as_bytes()).unwrap_or_default()
}

/// 按主题填充所有图标（在 apply_theme 中调用；主题切换时颜色随之更新）
fn apply_icons(window: &MainWindow, _dark: bool) {
    let icons = window.global::<Icons>();
    // Image.colorize 会与源图颜色相乘，因此 SVG 必须使用白色蒙版，才能在 Slint
    // 侧按组件的实际背景准确着色。
    let c = "#ffffff";
    icons.set_gamepad(icon_image(GAMEPAD_BODY, c));
    icons.set_settings(icon_image(SETTINGS_BODY, c));
    icons.set_trash(icon_image(TRASH_BODY, c));
    icons.set_zap(icon_image(ZAP_BODY, c));
    icons.set_square(icon_image(SQUARE_BODY, c));
    icons.set_wifi(icon_image(WIFI_BODY, c));
    icons.set_plug(icon_image(PLUG_BODY, c));
    icons.set_moon(icon_image(MOON_BODY, c));
    icons.set_sun(icon_image(SUN_BODY, c));
    icons.set_battery(icon_image(BATTERY_BODY, c));
    // 记录中实心圆（success 色）；暂停用描边圆
    let filled = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24"><circle cx="12" cy="12" r="8" fill="{}"/></svg>"#,
        c
    );
    icons.set_circle_on(slint::Image::load_from_svg_data(filled.as_bytes()).unwrap_or_default());
    icons.set_circle_off(icon_image(CIRCLE_BODY, c));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_interval_keeps_fractional_milliseconds() {
        assert_eq!(ui_refresh_interval(60), Duration::from_secs_f64(1.0 / 60.0));
        assert_eq!(
            ui_refresh_interval(180),
            Duration::from_secs_f64(1.0 / 180.0)
        );
        assert_eq!(ui_refresh_interval(1), Duration::from_secs_f64(1.0 / 30.0));
        assert_eq!(
            ui_refresh_interval(999),
            Duration::from_secs_f64(1.0 / 300.0)
        );
    }

    #[test]
    fn trail_points_are_compacted_into_three_paths() {
        let points = [
            GamepadHistoryPoint {
                timestamp: 1,
                position: (0.25, -0.5),
            },
            GamepadHistoryPoint {
                timestamp: 2,
                position: (0.75, 0.5),
            },
        ];
        let paths = trail_paths(&points, 2);
        assert!(paths[0].contains("625.0 750.0"));
        assert!(paths[1].contains("875.0 250.0"));
        assert!(paths[2].is_empty());
    }

    #[test]
    fn trail_paths_keep_only_the_requested_latest_points() {
        let points = (0..1_100)
            .map(|index| GamepadHistoryPoint {
                timestamp: index,
                position: (index as f32 / 1_100.0, 0.0),
            })
            .collect::<Vec<_>>();
        let paths = trail_paths(&points, MAX_TRAIL_DOTS);
        assert_eq!(trail_token(&points, MAX_TRAIL_DOTS), (1_000, 1_099));
        assert!(paths[0].starts_with("M 545.5 500.0"));
        assert!(!paths[0].starts_with("M 500.0 500.0"));
        assert!(paths.iter().all(|path| path.len() < 12_000));
    }

    #[test]
    fn outer_shape_paths_are_split_by_radius_status() {
        let mut shape = OuterShapeTracker::new();
        shape.radii[0] = Some(0.8);
        shape.radii[1] = Some(1.0);
        shape.radii[2] = Some(1.1);

        let [blue, green, red, blue_area, green_area, red_area] = shape_paths(&shape);
        assert!(!blue.is_empty());
        assert!(!green.is_empty());
        assert!(!red.is_empty());
        assert!(!blue_area.is_empty());
        assert!(!green_area.is_empty());
        assert!(!red_area.is_empty());
    }

    #[test]
    fn uniform_outer_shape_is_rendered_as_one_compact_fan() {
        let mut shape = OuterShapeTracker::new();
        shape.radii.fill(Some(0.8));
        let [blue, _, _, blue_area, _, _] = shape_paths(&shape);
        assert_eq!(blue.matches('M').count(), 1);
        assert_eq!(blue_area.matches('M').count(), 1);
    }

    #[test]
    fn outer_shape_starts_a_fresh_round_after_returning_to_center() {
        let mut shape = OuterShapeTracker::new();
        let now = Instant::now();
        assert!(shape.update(0.8, 0.0, now));
        assert_eq!(shape.radii.iter().flatten().count(), 1);

        assert!(!shape.update(0.0, 0.0, now + Duration::from_millis(1)));
        assert!(!shape.update(0.0, 0.0, now + Duration::from_millis(302)));
        assert_eq!(shape.phase, ShapePhase::Finished);

        assert!(shape.update(0.0, 1.1, now + Duration::from_millis(303)));
        assert_eq!(shape.phase, ShapePhase::Collecting);
        assert_eq!(shape.radii.iter().flatten().count(), 1);
    }

    #[test]
    fn outer_shape_interpolates_fast_neighboring_motion_without_overshoot() {
        let mut shape = OuterShapeTracker::new();
        let now = Instant::now();
        assert!(shape.update(0.8, 0.0, now));
        let angle = std::f32::consts::FRAC_PI_6;
        assert!(shape.update(
            angle.cos() * 0.9,
            angle.sin() * 0.9,
            now + Duration::from_millis(10),
        ));

        assert!(shape.radii.iter().flatten().count() >= 6);
        assert!(shape.radii.iter().flatten().all(|radius| *radius <= 0.9));
    }

    #[test]
    fn outer_shape_does_not_fill_an_implausible_jump() {
        let mut shape = OuterShapeTracker::new();
        let now = Instant::now();
        assert!(shape.update(0.8, 0.0, now));
        assert!(shape.update(-0.8, 0.0, now + Duration::from_millis(10)));
        assert_eq!(shape.radii.iter().flatten().count(), 2);
    }
}
