//! 游戏手柄管理模块 - 事件驱动采集线程 + 共享状态
//!
//! 架构（对应 docs/refactor-plan.md 线程模型重构）：
//!
//! ```text
//! InputBackend (gilrs/xinput)
//!      │  BackendEvent 事件流（仅变化产生）
//!      ▼
//! 采集线程 (collector, 1-4ms 循环)
//!      │  GamepadAnalyzer 增量统计 + 轨迹
//!      ▼
//! Arc<RwLock<HashMap<DeviceId, DeviceEntry>>>   ← UI 线程只读（16ms）
//! ```
//!
//! - 采集线程独占写入，UI 线程只读快照，无锁竞争
//! - 热插拔：Connected/Disconnected 事件直接增删设备

use crate::backend::InputBackend;
use crate::game_input::GameInputMonitor;
use crate::raw_input::{raw_rate_for_device, raw_rate_for_single_device, RawInputMonitor};
use crate::stats::GamepadAnalyzer;
use crate::types::{
    BackendEvent, DeviceDescriptor, DeviceId, GamepadHistoryPoint, InputSnapshot,
    VibrationCapability,
};
use anyhow::{Context, Result};
use log::{debug, error, info, warn};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 实时快照发布间隔——批量写减少锁竞争
const PUBLISH_INTERVAL: Duration = Duration::from_millis(4);
/// 轨迹最多按显示刷新级别发布；历史未变化时不复制。
const HISTORY_PUBLISH_INTERVAL: Duration = Duration::from_millis(16);
/// 统计卡无需按采集频率刷新。
const STATS_PUBLISH_INTERVAL: Duration = Duration::from_millis(100);
/// 每侧摇杆默认保留的轨迹点数（可由设置动态调整）
const DEFAULT_HISTORY_CAP: usize = 2000;
/// 方向扇区数
const DIRECTION_SECTORS: usize = 8;

/// 单设备共享条目（UI 只读）
#[derive(Debug, Clone)]
pub struct DeviceEntry {
    pub descriptor: DeviceDescriptor,
    pub snapshot: InputSnapshot,
    pub stats: crate::stats::AnalyzerStats,
    pub left_history: Arc<[GamepadHistoryPoint]>,
    pub right_history: Arc<[GamepadHistoryPoint]>,
    /// 与分析器轨迹版本一致；UI 用于跳过未变化模型。
    pub history_revision: u64,
    pub connected: bool,
    /// 震动能力（Connected 时由后端查询，UI 据此显示滑杆）
    pub vibration: VibrationCapability,
}

impl DeviceEntry {
    /// 电池百分比（UI 显示用；Unknown 为 -1 由 UI 隐藏）
    pub fn battery_percent(&self) -> i32 {
        let power = &self.descriptor.power;
        if !power.wireless {
            return -1;
        }
        power
            .percent
            .map(|percent| i32::from(percent.min(100)))
            .unwrap_or_else(|| power.level.bar_percent())
    }
}

/// 游戏手柄管理器
pub struct GamepadManager {
    /// 输入后端（运行时切换 gilrs / xinput）
    backend: Box<dyn InputBackend + Send>,
    /// 共享设备状态（采集线程写，UI 读）
    devices: Arc<RwLock<HashMap<DeviceId, DeviceEntry>>>,
    /// 活跃设备 ID（Arc 共享给采集线程，用于定位震动目标）
    active_device: Arc<AtomicU32>,
    running: Arc<AtomicBool>,
    collector: Option<JoinHandle<()>>,
    /// "清空历史"请求队列（UI → 采集线程）
    clear_requests: Arc<Mutex<Vec<DeviceId>>>,
    clear_pending: Arc<AtomicBool>,
    backend_name: &'static str,
    /// 全局记录开关（采集线程共享；关闭后停止统计与轨迹记录）
    record_log: Arc<AtomicBool>,
    /// 轨迹记录开关（采集线程共享；关闭后不保留历史点）
    trail_recording: Arc<AtomicBool>,
    history_cap: Arc<AtomicUsize>,
    /// 创建后端时是否启用虚拟调试手柄
    debug_virtual: bool,
    /// 震动指令（UI 写入，采集线程应用到后端）
    vibration_cmd: Arc<RwLock<[f32; 4]>>,
    vibration_revision: Arc<AtomicU32>,
    /// 独立 Raw Input 线程；只统计原始 HID 报告，不替代输入后端。
    raw_input: RawInputMonitor,
    /// 独立 GameInput 线程；只统计 GIP 原始设备报告，不替代输入后端。
    game_input: GameInputMonitor,
}

impl GamepadManager {
    /// 创建管理器（不启动采集线程，调用 start()）
    pub fn new(backend: Box<dyn InputBackend + Send>, debug_virtual: bool) -> Result<Self> {
        let backend_name = backend.name();

        Ok(Self {
            backend,
            devices: Arc::new(RwLock::new(HashMap::new())),
            active_device: Arc::new(AtomicU32::new(0)),
            running: Arc::new(AtomicBool::new(false)),
            collector: None,
            clear_requests: Arc::new(Mutex::new(Vec::new())),
            clear_pending: Arc::new(AtomicBool::new(false)),
            backend_name,
            record_log: Arc::new(AtomicBool::new(true)),
            trail_recording: Arc::new(AtomicBool::new(true)),
            history_cap: Arc::new(AtomicUsize::new(DEFAULT_HISTORY_CAP)),
            debug_virtual,
            vibration_cmd: Arc::new(RwLock::new([0.0; 4])),
            vibration_revision: Arc::new(AtomicU32::new(0)),
            raw_input: RawInputMonitor::new(),
            game_input: GameInputMonitor::new(),
        })
    }

    /// 启动采集线程
    pub fn start(&mut self) -> Result<()> {
        if self.running.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.running.store(true, Ordering::Relaxed);
        info!("启动采集线程（后端: {}）", self.backend_name);

        match self.raw_input.start() {
            Ok(()) => info!("Raw Input 原始 HID 报告监听已启动"),
            Err(error) => {
                // Raw Input 仅用于增强遥测；初始化失败不影响 WGI/XInput 正常输入。
                debug!("Raw Input 原始报告率不可用: {error}");
            }
        }

        match self.game_input.start() {
            Ok(()) => info!("GameInput/GIP 原始报告监听已启动"),
            Err(error) => {
                // GameInput 是可选增强遥测；没有运行库或不支持 GIP 原始报告时，
                // 保持空值并继续使用 Raw Input/WGI/XInput。
                debug!("GameInput/GIP 原始报告率不可用: {error}");
            }
        }

        let mut backend = std::mem::replace(
            &mut self.backend,
            Box::new(UnavailableBackend) as Box<dyn InputBackend + Send>,
        );
        let devices = self.devices.clone();
        let active_device = self.active_device.clone();
        let running = self.running.clone();
        let clear_requests = self.clear_requests.clone();
        let clear_pending = self.clear_pending.clone();
        let record_log = self.record_log.clone();
        let trail_recording = self.trail_recording.clone();
        let history_cap = self.history_cap.clone();
        let vibration_cmd = self.vibration_cmd.clone();
        let vibration_revision = self.vibration_revision.clone();
        let raw_input = self.raw_input.telemetry();
        let game_input = self.game_input.telemetry();

        self.collector = Some(
            std::thread::Builder::new()
                .name("gamepad-collector".into())
                .spawn(move || {
                    // 分析器（采集线程独占）
                    let mut analyzers: HashMap<DeviceId, GamepadAnalyzer> = HashMap::new();
                    let now = Instant::now();
                    let mut last_publish = now - PUBLISH_INTERVAL;
                    let mut last_history_publish = now - HISTORY_PUBLISH_INTERVAL;
                    let mut last_stats_publish = now - STATS_PUBLISH_INTERVAL;
                    let mut last_rate_update = Instant::now();
                    let mut last_vibration_revision: Option<u32> = None;
                    let mut last_recording = record_log.load(Ordering::Relaxed);
                    let mut last_trail_recording = trail_recording.load(Ordering::Acquire);
                    let mut last_history_cap = history_cap.load(Ordering::Relaxed);
                    let mut events: Vec<BackendEvent> = Vec::with_capacity(16);
                    let mut next_poll = Instant::now();

                    loop {
                        if !running.load(Ordering::Relaxed) {
                            break;
                        }

                        events.clear();
                        if let Err(e) = backend.poll_events(&mut events) {
                            // 后端失败不崩溃：记录并继续
                            error!("后端 poll_events 失败: {e}");
                        }
                        // 事件发现时刻（比循环开始时刻更接近真实到达时间，
                        // 避免把 poll 耗时计入事件间隔）
                        let discovered = Instant::now();

                        // 轨迹显示开关在分发事件前同步，避免关闭后仍把本批事件写入旧轨迹。
                        let requested_trail_recording = trail_recording.load(Ordering::Acquire);
                        if requested_trail_recording != last_trail_recording {
                            for analyzer in analyzers.values_mut() {
                                analyzer.set_trail_recording(requested_trail_recording);
                            }
                            last_trail_recording = requested_trail_recording;
                        }

                        // 消费"清空历史"请求
                        if clear_pending.swap(false, Ordering::AcqRel) {
                            let mut guard = clear_requests.lock().unwrap();
                            for id in guard.drain(..) {
                                if let Some(a) = analyzers.get_mut(&id) {
                                    a.reset();
                                }
                            }
                        }

                        // 分发事件
                        for event in &events {
                            match event {
                                BackendEvent::Connected(desc) => {
                                    info!("设备接入: {} (id={})", desc.name, desc.id);
                                    let vib = backend.vibration_capability(desc.id);
                                    debug!("设备 {} 震动能力: {}", desc.name, vib.description);
                                    let mut analyzer = GamepadAnalyzer::new(
                                        last_history_cap,
                                        DIRECTION_SECTORS,
                                        backend.report_rate_hz(),
                                    );
                                    analyzer.set_recording(last_recording);
                                    analyzer.set_trail_recording(last_trail_recording);
                                    analyzers.insert(desc.id, analyzer);
                                    let mut map = devices.write().unwrap();
                                    map.insert(
                                        desc.id,
                                        DeviceEntry {
                                            descriptor: desc.clone(),
                                            snapshot: InputSnapshot::default(),
                                            stats: Default::default(),
                                            left_history: Arc::from(
                                                Vec::<GamepadHistoryPoint>::new(),
                                            ),
                                            right_history: Arc::from(
                                                Vec::<GamepadHistoryPoint>::new(),
                                            ),
                                            history_revision: 0,
                                            connected: true,
                                            vibration: vib,
                                        },
                                    );
                                }
                                BackendEvent::Disconnected(id) => {
                                    warn!("设备拔出: id={id}");
                                    analyzers.remove(id);
                                    let mut map = devices.write().unwrap();
                                    if let Some(entry) = map.get_mut(id) {
                                        entry.connected = false;
                                    }
                                }
                                BackendEvent::PowerChanged { device, power } => {
                                    let mut map = devices.write().unwrap();
                                    if let Some(entry) = map.get_mut(device) {
                                        entry.descriptor.power = power.clone();
                                    }
                                }
                                _ => {
                                    let dev = event_device(event);
                                    if let Some(analyzer) = analyzers.get_mut(&dev) {
                                        analyzer.on_event(event, discovered);
                                    }
                                }
                            }
                        }

                        let requested_history_cap = history_cap.load(Ordering::Relaxed);
                        if requested_history_cap != last_history_cap {
                            for analyzer in analyzers.values_mut() {
                                analyzer.set_history_cap(requested_history_cap);
                            }
                            last_history_cap = requested_history_cap;
                        }

                        // 全局记录开关同步：关闭时停止统计与轨迹记录（数据保留，冻结显示）
                        let recording = record_log.load(Ordering::Relaxed);
                        if recording != last_recording {
                            for analyzer in analyzers.values_mut() {
                                analyzer.set_recording(recording);
                            }
                            last_recording = recording;
                        }

                        // 应用震动指令（仅活跃设备；值变化才调用后端，避免刷屏）
                        {
                            let revision = vibration_revision.load(Ordering::Acquire);
                            if last_vibration_revision != Some(revision) {
                                last_vibration_revision = Some(revision);
                                let cmd = *vibration_cmd.read().unwrap();
                                let target = active_device.load(Ordering::Relaxed);
                                if let Some(dev) = devices.read().unwrap().values().find(|e| {
                                    e.descriptor.id == target
                                        && e.connected
                                        && e.vibration.supported
                                }) {
                                    if let Err(e) = backend.set_vibration(
                                        dev.descriptor.id,
                                        cmd[0],
                                        cmd[1],
                                        cmd[2],
                                        cmd[3],
                                    ) {
                                        warn!("设置震动失败: {e}");
                                    }
                                } else if cmd != [0.0; 4] {
                                    // 无可用设备：清空指令
                                    *vibration_cmd.write().unwrap() = [0.0; 4];
                                }
                            }
                        }

                        // 定期刷新后端状态报告率，并独立刷新两层原始报告率。
                        let publish_now = Instant::now();
                        if publish_now.duration_since(last_rate_update)
                            >= Duration::from_millis(500)
                        {
                            let rate = backend.take_report_rate();
                            let elapsed = publish_now.duration_since(last_rate_update);
                            let mut raw_rates = game_input.snapshot_rates(elapsed);
                            raw_rates.extend(raw_input.snapshot_rates(elapsed));
                            let descriptors = devices
                                .read()
                                .unwrap()
                                .iter()
                                .map(|(id, entry)| (*id, entry.descriptor.clone()))
                                .collect::<HashMap<_, _>>();
                            debug!(
                                "后端状态报告率更新: {rate:?}, 原始报告设备数: {}",
                                raw_rates.len()
                            );
                            for raw_rate in &raw_rates {
                                debug!(
                                    "原始报告统计: source={:?} vid={:?} pid={:?} usage={:?}:{:?} reports={} messages={} batched={} hz={:?} path={}",
                                    raw_rate.source,
                                    raw_rate.vendor_id,
                                    raw_rate.product_id,
                                    raw_rate.usage_page,
                                    raw_rate.usage,
                                    raw_rate.report_count,
                                    raw_rate.message_count,
                                    raw_rate.batched_report_count,
                                    raw_rate.report_hz,
                                    raw_rate.device_path,
                                );
                            }
                            let single_device_fallback = (analyzers.len() == 1)
                                .then(|| raw_rate_for_single_device(&raw_rates))
                                .flatten();
                            for (id, analyzer) in analyzers.iter_mut() {
                                analyzer.set_report_rate(rate);
                                let matched_raw_rate = descriptors.get(id).and_then(|descriptor| {
                                    raw_rate_for_device(descriptor, &raw_rates)
                                });
                                let raw_rate = matched_raw_rate.or(single_device_fallback);
                                if let Some(descriptor) = descriptors.get(id) {
                                    debug!(
                                        "原始报告关联: id={} name={} physical={:?}:{:?} interface={:?}:{:?} hz={:?}",
                                        id,
                                        descriptor.name,
                                        descriptor.vendor_id,
                                        descriptor.product_id,
                                        descriptor.interface_vendor_id,
                                        descriptor.interface_product_id,
                                        raw_rate,
                                    );
                                }
                                if matched_raw_rate.is_none() && raw_rate.is_some() {
                                    debug!(
                                        "设备 {id} 使用单设备原始报告回退关联，原始报告率={raw_rate:?}"
                                    );
                                }
                                analyzer.set_raw_report_rate(raw_rate);
                            }
                            last_rate_update = publish_now;
                        }

                        // 周期性发布共享快照（批量写）
                        if publish_now.duration_since(last_publish) >= PUBLISH_INTERVAL {
                            let publish_history = publish_now.duration_since(last_history_publish)
                                >= HISTORY_PUBLISH_INTERVAL;
                            let publish_stats = publish_now.duration_since(last_stats_publish)
                                >= STATS_PUBLISH_INTERVAL;
                            let mut map = devices.write().unwrap();
                            for (id, entry) in map.iter_mut() {
                                if entry.connected {
                                    if let Some(analyzer) = analyzers.get_mut(id) {
                                        entry.snapshot = analyzer.snapshot().clone();
                                        if publish_stats {
                                            entry.stats = analyzer.stats();
                                        }
                                        let revision = analyzer.history_revision();
                                        if publish_history && revision != entry.history_revision {
                                            entry.left_history = Arc::from(
                                                analyzer
                                                    .left_history
                                                    .iter()
                                                    .cloned()
                                                    .collect::<Vec<_>>(),
                                            );
                                            entry.right_history = Arc::from(
                                                analyzer
                                                    .right_history
                                                    .iter()
                                                    .cloned()
                                                    .collect::<Vec<_>>(),
                                            );
                                            entry.history_revision = revision;
                                        }
                                    }
                                }
                            }
                            last_publish = publish_now;
                            if publish_history {
                                last_history_publish = publish_now;
                            }
                            if publish_stats {
                                last_stats_publish = publish_now;
                            }
                        }

                        // 基于绝对 deadline 节流，避免每轮工作耗时造成持续漂移。
                        next_poll += backend.poll_interval();
                        let after_work = Instant::now();
                        if after_work < next_poll {
                            std::thread::sleep(next_poll - after_work);
                        } else {
                            next_poll = after_work;
                        }
                    }

                    info!("采集线程退出");
                })
                .context("无法创建采集线程")?,
        );

        Ok(())
    }

    /// 停止采集线程（阻塞等待退出）
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        self.game_input.stop();
        self.raw_input.stop();
        if let Some(handle) = self.collector.take() {
            let _ = handle.join();
        }
    }

    /// 运行时切换输入后端（设置面板调用；UI 线程持写锁）
    pub fn switch_backend(&mut self, kind: crate::backend::BackendKind) -> Result<()> {
        info!("正在切换输入后端: {}", kind.as_str());
        self.stop();
        let backend = crate::backend::create_backend(kind, self.debug_virtual)?;
        self.backend = backend;
        self.backend_name = self.backend.name();
        // 新旧后端设备不兼容，清空状态
        self.devices.write().unwrap().clear();
        self.active_device.store(0, Ordering::Relaxed);
        self.start()?;
        info!("输入后端已切换: {}", self.backend_name);
        Ok(())
    }

    /// 全局记录开关（false = 停止统计与轨迹记录，实时状态照常）
    pub fn set_record_log(&self, on: bool) {
        self.record_log.store(on, Ordering::Relaxed);
        info!("记录统计/轨迹: {}", if on { "开" } else { "关" });
    }

    /// 当前记录状态
    pub fn record_log(&self) -> bool {
        self.record_log.load(Ordering::Relaxed)
    }

    /// 设置轨迹记录开关；关闭后立即清空分析器历史，重新开启从空轨迹开始。
    pub fn set_trail_recording(&self, on: bool) {
        let previous = self.trail_recording.swap(on, Ordering::AcqRel);
        if previous == on {
            return;
        }
        // 先清空已发布快照，避免 UI 在采集线程同步开关前读到旧点。
        let mut devices = self.devices.write().unwrap();
        for entry in devices.values_mut() {
            entry.left_history = Arc::from(Vec::<GamepadHistoryPoint>::new());
            entry.right_history = Arc::from(Vec::<GamepadHistoryPoint>::new());
            entry.history_revision = entry.history_revision.wrapping_add(1);
        }
        info!("轨迹记录: {}", if on { "开" } else { "关" });
    }

    /// 设置每侧摇杆的历史点上限（100-8000），当前设备会在采集线程中同步调整。
    pub fn set_history_size(&self, size: usize) {
        self.history_cap
            .store(size.clamp(100, 8000), Ordering::Relaxed);
    }

    /// 设置活跃设备的震动（值 0.0-1.0：左/右/左扳机/右扳机）
    ///
    /// UI 滑块拖动时调用；采集线程把变化应用到后端（静止手柄/不支持后端忽略）。
    pub fn set_vibration(&self, left: f32, right: f32, left_trigger: f32, right_trigger: f32) {
        let mut cmd = self.vibration_cmd.write().unwrap();
        cmd[0] = left.clamp(0.0, 1.0);
        cmd[1] = right.clamp(0.0, 1.0);
        cmd[2] = left_trigger.clamp(0.0, 1.0);
        cmd[3] = right_trigger.clamp(0.0, 1.0);
        drop(cmd);
        self.vibration_revision.fetch_add(1, Ordering::Release);
    }

    /// 后端名称
    pub fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    /// 当前设备 ID 列表（升序）
    pub fn device_ids(&self) -> Vec<DeviceId> {
        let map = self.devices.read().unwrap();
        let mut ids: Vec<DeviceId> = map
            .iter()
            .filter(|(_, e)| e.connected)
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// 读取单设备条目（克隆，UI 用）
    pub fn entry(&self, id: DeviceId) -> Option<DeviceEntry> {
        let map = self.devices.read().unwrap();
        map.get(&id).filter(|e| e.connected).cloned()
    }

    /// 所有设备条目（按 ID 排序）
    pub fn entries(&self) -> Vec<DeviceEntry> {
        let map = self.devices.read().unwrap();
        let mut list: Vec<DeviceEntry> = map.values().filter(|e| e.connected).cloned().collect();
        list.sort_by_key(|e| e.descriptor.id);
        list
    }

    /// 活跃设备条目
    pub fn active_entry(&self) -> Option<DeviceEntry> {
        let id = self.active_device.load(Ordering::Relaxed);
        self.entry(id)
    }

    /// 设置活跃设备
    pub fn set_active(&self, id: DeviceId) -> bool {
        if self.entry(id).is_some() {
            self.active_device.store(id, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    /// 确保活跃设备有效（拔出时自动切换到第一个可用设备，返回是否发生切换）
    pub fn ensure_active_valid(&self) -> bool {
        let current = self.active_device.load(Ordering::Relaxed);
        if self.entry(current).is_some() {
            return false;
        }
        if let Some(first) = self.device_ids().first() {
            self.active_device.store(*first, Ordering::Relaxed);
            info!("活跃设备自动切换 -> {first}");
        } else {
            self.active_device.store(0, Ordering::Relaxed);
        }
        true
    }

    /// 请求清空指定设备的历史与统计（UI 线程调用，采集线程执行）
    pub fn clear_device_history(&self, id: DeviceId) {
        self.clear_requests.lock().unwrap().push(id);
        self.clear_pending.store(true, Ordering::Release);
        log::info!("已请求清空设备 {id} 历史");
    }

    /// 请求清空所有设备
    pub fn clear_all_history(&self) {
        for id in self.device_ids() {
            self.clear_device_history(id);
        }
    }

    /// 是否有任何已连接设备
    pub fn has_devices(&self) -> bool {
        !self.device_ids().is_empty()
    }

    /// 当前设备数量
    pub fn device_count(&self) -> usize {
        self.device_ids().len()
    }
}

impl Drop for GamepadManager {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 获取事件对应的设备 ID（Connected/Disconnected 不参与分析器）
fn event_device(event: &BackendEvent) -> DeviceId {
    match event {
        BackendEvent::AxisChanged { device, .. } => *device,
        BackendEvent::ButtonChanged { device, .. } => *device,
        BackendEvent::PowerChanged { device, .. } => *device,
        _ => 0,
    }
}

/// 占位后端（start() 腾出 backend 字段用，实际不会产生事件）
struct UnavailableBackend;

impl InputBackend for UnavailableBackend {
    fn name(&self) -> &'static str {
        "unavailable"
    }
    fn poll_events(&mut self, _out: &mut Vec<BackendEvent>) -> Result<()> {
        Ok(())
    }
}
