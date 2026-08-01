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
use crate::stats::GamepadAnalyzer;
use crate::types::{
    BackendEvent, DeviceDescriptor, DeviceId, GamepadHistoryPoint, InputSnapshot,
    VibrationCapability,
};
use anyhow::{Context, Result};
use log::{debug, error, info, warn};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 采集轮询间隔（毫秒）——数据事件率由手柄决定，此间隔只影响检测延迟
const COLLECT_INTERVAL: Duration = Duration::from_millis(1);
/// 共享状态发布间隔（毫秒）——批量写减少锁竞争
const PUBLISH_INTERVAL: Duration = Duration::from_millis(4);
/// 每个设备保留的轨迹点数（UI 用）
const HISTORY_CAP: usize = 4000; // 更长的历史窗口（UI 侧按"越老越稀疏"采样显示）
/// 方向扇区数
const DIRECTION_SECTORS: usize = 8;

/// 单设备共享条目（UI 只读）
#[derive(Debug, Clone)]
pub struct DeviceEntry {
    pub descriptor: DeviceDescriptor,
    pub snapshot: InputSnapshot,
    pub stats: crate::stats::AnalyzerStats,
    pub left_history: Vec<GamepadHistoryPoint>,
    pub right_history: Vec<GamepadHistoryPoint>,
    pub connected: bool,
    /// 震动能力（Connected 时由后端查询，UI 据此显示滑杆）
    pub vibration: VibrationCapability,
}

impl DeviceEntry {
    /// 电池百分比（UI 显示用；Unknown 为 -1 由 UI 隐藏）
    pub fn battery_percent(&self) -> i32 {
        match self.descriptor.power.level {
            crate::types::PowerLevel::Full => 100,
            crate::types::PowerLevel::Medium => 66,
            crate::types::PowerLevel::Low => 33,
            crate::types::PowerLevel::Empty => 10,
            crate::types::PowerLevel::Unknown => -1,
        }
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
    backend_name: &'static str,
    /// 记录日志开关（采集线程共享；关闭后停止轨迹/统计记录）
    record_log: Arc<AtomicBool>,
    /// 创建后端时是否启用虚拟调试手柄
    debug_virtual: bool,
    /// 震动指令（UI 写入，采集线程应用到后端）
    vibration_cmd: Arc<RwLock<[f32; 4]>>,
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
            backend_name,
            record_log: Arc::new(AtomicBool::new(true)),
            debug_virtual,
            vibration_cmd: Arc::new(RwLock::new([0.0; 4])),
        })
    }

    /// 启动采集线程
    pub fn start(&mut self) -> Result<()> {
        if self.running.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.running.store(true, Ordering::Relaxed);
        info!("启动采集线程（后端: {}）", self.backend_name);

        let mut backend = std::mem::replace(
            &mut self.backend,
            Box::new(UnavailableBackend) as Box<dyn InputBackend + Send>,
        );
        let devices = self.devices.clone();
        let active_device = self.active_device.clone();
        let running = self.running.clone();
        let clear_requests = self.clear_requests.clone();
        let record_log = self.record_log.clone();
        let vibration_cmd = self.vibration_cmd.clone();

        self.collector = Some(
            std::thread::Builder::new()
                .name("gamepad-collector".into())
                .spawn(move || {
                    // 分析器（采集线程独占）
                    let mut analyzers: HashMap<DeviceId, GamepadAnalyzer> = HashMap::new();
                    let mut last_publish = Instant::now();
                    let mut last_rate_update = Instant::now();
                    let mut last_vibration = [0.0f32; 4];

                    loop {
                        if !running.load(Ordering::Relaxed) {
                            break;
                        }

                        let now = Instant::now();
                        let mut events: Vec<BackendEvent> = Vec::with_capacity(16);
                        if let Err(e) = backend.poll_events(&mut events) {
                            // 后端失败不崩溃：记录并继续
                            error!("后端 poll_events 失败: {e}");
                        }
                        // 事件发现时刻（比循环开始时刻更接近真实到达时间，
                        // 避免把 poll 耗时计入事件间隔）
                        let discovered = Instant::now();

                        // 消费"清空历史"请求
                        let pending: Vec<DeviceId> = {
                            let mut guard = clear_requests.lock().unwrap();
                            guard.drain(..).collect()
                        };
                        for id in pending {
                            if let Some(a) = analyzers.get_mut(&id) {
                                a.reset();
                            }
                        }

                        // 分发事件
                        for event in &events {
                            match event {
                                BackendEvent::Connected(desc) => {
                                    info!("设备接入: {} (id={})", desc.name, desc.id);
                                    let vib = backend.vibration_capability(desc.id);
                                    debug!("设备 {} 震动能力: {}", desc.name, vib.description);
                                    let analyzer = GamepadAnalyzer::new(
                                        HISTORY_CAP,
                                        DIRECTION_SECTORS,
                                        backend.report_rate_hz(),
                                    );
                                    analyzers.insert(desc.id, analyzer);
                                    let mut map = devices.write().unwrap();
                                    map.insert(
                                        desc.id,
                                        DeviceEntry {
                                            descriptor: desc.clone(),
                                            snapshot: InputSnapshot::default(),
                                            stats: Default::default(),
                                            left_history: Vec::new(),
                                            right_history: Vec::new(),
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
                                _ => {
                                    let dev = event_device(event);
                                    if let Some(analyzer) = analyzers.get_mut(&dev) {
                                        analyzer.on_event(event, discovered);
                                    }
                                }
                            }
                        }

                        // 记录日志开关同步：关闭时停止轨迹/统计记录（数据保留，冻结显示）
                        let recording = record_log.load(Ordering::Relaxed);
                        for analyzer in analyzers.values_mut() {
                            analyzer.set_recording(recording);
                        }

                        // 应用震动指令（仅活跃设备；值变化才调用后端，避免刷屏）
                        {
                            let cmd = *vibration_cmd.read().unwrap();
                            if cmd != last_vibration {
                                last_vibration = cmd;
                                let target = active_device.load(Ordering::Relaxed);
                                if let Some(dev) = devices
                                    .read()
                                    .unwrap()
                                    .values()
                                    .find(|e| {
                                        e.descriptor.id == target
                                            && e.connected
                                            && e.vibration.supported
                                    })
                                {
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
                                    last_vibration = [0.0; 4];
                                }
                            }
                        }

                        // 定期刷新后端动态报告率（真实报告率：WGI timestamp 率 / XInput packet 率）
                        if now.duration_since(last_rate_update) >= Duration::from_millis(500) {
                            let rate = backend.take_report_rate();
                            debug!("后端报告率更新: {rate:?}");
                            for analyzer in analyzers.values_mut() {
                                analyzer.set_report_rate(rate);
                            }
                            last_rate_update = now;
                        }

                        // 周期性发布共享快照（批量写）
                        if now.duration_since(last_publish) >= PUBLISH_INTERVAL {
                            let mut map = devices.write().unwrap();
                            for (id, entry) in map.iter_mut() {
                                if entry.connected {
                                    if let Some(analyzer) = analyzers.get_mut(id) {
                                        entry.snapshot = analyzer.snapshot().clone();
                                        entry.stats = analyzer.stats();
                                        entry.left_history =
                                            analyzer.left_history.iter().cloned().collect();
                                        entry.right_history =
                                            analyzer.right_history.iter().cloned().collect();
                                    }
                                }
                            }
                            last_publish = now;
                        }

                        // 节流：保证 poll 间隔 >= 1ms
                        let elapsed = now.elapsed();
                        if elapsed < COLLECT_INTERVAL {
                            std::thread::sleep(COLLECT_INTERVAL - elapsed);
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

    /// 记录日志开关（false = 停止轨迹/统计记录，实时状态照常）
    pub fn set_record_log(&self, on: bool) {
        self.record_log.store(on, Ordering::Relaxed);
        info!("记录日志: {}", if on { "开" } else { "关" });
    }

    /// 当前记录状态
    pub fn record_log(&self) -> bool {
        self.record_log.load(Ordering::Relaxed)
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

