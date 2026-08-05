//! 统计模块 - 增量 O(1) 聚合，杜绝全量遍历与 NaN/Inf
//!
//! 设计要点（对应 docs/algorithm-review.md）：
//! - `PollingStats`：滑动窗口间隔序列，增量维护 sum/sumsq/min/max，对数直方图求分位数（P50/P95/P99），无排序
//! - `DirectionBins`：均匀 N 扇区（默认 8）方向分桶，记录每扇区最大半径
//! - `RadiusStats`：主流 Circularity Error = mean(|r-1|)，仅统计全推样本（r > 0.8），最小样本数门限
//! - `GamepadAnalyzer`：按设备聚合事件流，所有统计增量更新，输出 Option 而非 NaN/Inf

use crate::types::{Axis, BackendEvent, ButtonIdx, GamepadHistoryPoint, InputSnapshot};
use std::collections::VecDeque;
use std::time::Instant;

// ============================ PollingStats ============================

/// 对数直方图分桶数（128 桶覆盖 16us..=1s，每桶约 1/8 倍频程）
const HIST_BINS: usize = 128;
/// 直方图下限 log2(16us)
const HIST_FLOOR_LOG2: f64 = 4.0;
/// 直方图上限 log2(1s)
const HIST_CEIL_LOG2: f64 = 20.0;
const HIST_STEP: f64 = (HIST_CEIL_LOG2 - HIST_FLOOR_LOG2) / HIST_BINS as f64;

/// 窗口内的间隔统计（全部 Option，无 NaN/Inf）
#[derive(Debug, Clone, Default)]
pub struct IntervalStats {
    /// 平均速率 Hz（1 / 平均间隔）
    pub avg_rate_hz: Option<f64>,
    pub min_rate_hz: Option<f64>,
    pub max_rate_hz: Option<f64>,
    /// 平均/最小/最大间隔（us）
    pub avg_interval_us: Option<f64>,
    pub min_interval_us: Option<f64>,
    pub max_interval_us: Option<f64>,
    /// 间隔标准差（us）
    pub stddev_us: Option<f64>,
    pub p50_us: Option<f64>,
    pub p95_us: Option<f64>,
    pub p99_us: Option<f64>,
}

/// 滑动窗口间隔统计（增量 O(1)）
#[derive(Debug, Clone)]
pub struct PollingStats {
    window: usize,
    intervals: VecDeque<f64>,
    sum: f64,
    sumsq: f64,
    min: f64,
    max: f64,
    hist: [u32; HIST_BINS],
    n: u64,
}

impl Default for PollingStats {
    fn default() -> Self {
        Self::new(500)
    }
}

impl PollingStats {
    /// 创建统计器，window 为保留的间隔样本数
    pub fn new(window: usize) -> Self {
        Self {
            window: window.max(2),
            intervals: VecDeque::with_capacity(window),
            sum: 0.0,
            sumsq: 0.0,
            min: f64::INFINITY,
            max: 0.0,
            hist: [0; HIST_BINS],
            n: 0,
        }
    }

    /// 记录一个间隔（us）。interval_us 必须 > 0（<=0 为时钟回拨/同批事件，直接丢弃）
    pub fn record_interval_us(&mut self, interval_us: f64) {
        if interval_us <= 0.0 || !interval_us.is_finite() {
            return;
        }
        self.n += 1;

        // 窗口滚动：弹出最旧样本，从聚合中减去
        if self.intervals.len() >= self.window {
            if let Some(old) = self.intervals.pop_front() {
                self.sum -= old;
                self.sumsq -= old * old;
                // 直方图减一
                let bin = log2_bin(old);
                self.hist[bin] = self.hist[bin].saturating_sub(1);
                // min/max 失效：被弹出的样本恰为极值时需重扫窗口
                if old == self.min || old == self.max {
                    self.recompute_minmax();
                }
            }
        }

        self.intervals.push_back(interval_us);
        self.sum += interval_us;
        self.sumsq += interval_us * interval_us;
        self.min = self.min.min(interval_us);
        self.max = self.max.max(interval_us);
        self.hist[log2_bin(interval_us)] += 1;
    }

    /// 清除窗口
    pub fn clear(&mut self) {
        self.intervals.clear();
        self.sum = 0.0;
        self.sumsq = 0.0;
        self.min = f64::INFINITY;
        self.max = 0.0;
        self.hist = [0; HIST_BINS];
        self.n = 0;
    }

    /// 极值被弹出后重扫窗口（O(window)，仅极值弹出时触发）
    fn recompute_minmax(&mut self) {
        self.min = f64::INFINITY;
        self.max = 0.0;
        for &v in &self.intervals {
            if v < self.min {
                self.min = v;
            }
            if v > self.max {
                self.max = v;
            }
        }
    }

    /// 当前窗口内样本数
    pub fn len(&self) -> usize {
        self.intervals.len()
    }

    pub fn is_empty(&self) -> bool {
        self.intervals.is_empty()
    }

    /// 全生命周期事件总数（用于 drop_rate 参考）
    pub fn total_events(&self) -> u64 {
        self.n
    }

    /// 计算当前窗口统计（窗口内 <2 个样本时返回 None）
    pub fn snapshot(&self) -> IntervalStats {
        let mut out = IntervalStats::default();
        let n = self.intervals.len();
        if n < 2 {
            return out;
        }

        let avg = self.sum / n as f64;
        let variance = (self.sumsq / n as f64 - avg * avg).max(0.0);
        out.avg_interval_us = Some(avg);
        out.min_interval_us = Some(self.min);
        out.max_interval_us = Some(self.max);
        out.stddev_us = Some(variance.sqrt());
        out.avg_rate_hz = Some(1_000_000.0 / avg);
        out.min_rate_hz = Some(1_000_000.0 / self.max);
        out.max_rate_hz = Some(1_000_000.0 / self.min);
        out.p50_us = self.percentile(0.50);
        out.p95_us = self.percentile(0.95);
        out.p99_us = self.percentile(0.99);
        out
    }

    /// 近似分位数（对数直方图线性插值）
    fn percentile(&self, q: f64) -> Option<f64> {
        let total: u64 = self.intervals.len() as u64;
        if total == 0 {
            return None;
        }
        let target = (q * total as f64).ceil().max(1.0) as u64;
        let mut acc: u64 = 0;
        for (i, count) in self.hist.iter().enumerate() {
            acc += *count as u64;
            if acc >= target {
                // 桶边界近似
                let lo = 2f64.powf(HIST_FLOOR_LOG2 + i as f64 * HIST_STEP);
                let hi = 2f64.powf(HIST_FLOOR_LOG2 + (i + 1) as f64 * HIST_STEP);
                let frac = if *count > 0 {
                    (acc - target) as f64 / *count as f64
                } else {
                    0.0
                };
                return Some(hi - (hi - lo) * frac);
            }
        }
        None
    }
}

fn log2_bin(value: f64) -> usize {
    let log2 = value
        .max(1.0)
        .log2()
        .clamp(HIST_FLOOR_LOG2, HIST_CEIL_LOG2 - 1e-9);
    (((log2 - HIST_FLOOR_LOG2) / HIST_STEP) as usize).min(HIST_BINS - 1)
}

// ============================ DirectionBins ============================

/// 均匀 N 扇区方向分桶（默认 8 扇区，修正 master 的非均匀分桶缺陷）
#[derive(Debug, Clone)]
pub struct DirectionBins {
    sectors: usize,
    max_radius: Vec<f32>,
    /// 全局最大半径（coverage）
    pub coverage: f32,
}

impl DirectionBins {
    pub fn new(sectors: usize) -> Self {
        Self {
            sectors: sectors.max(4),
            max_radius: vec![0.0; sectors.max(4)],
            coverage: 0.0,
        }
    }

    /// 记录一个样本点（轴坐标，-1..=1）
    pub fn record(&mut self, x: f32, y: f32) {
        let r = (x * x + y * y).sqrt();
        if r <= f32::EPSILON {
            return;
        }
        self.coverage = self.coverage.max(r);
        // atan2 -> [0, 2π) 均匀分扇区，0 = 正右方向（屏幕东）
        let angle = f64::from(y).atan2(f64::from(x)); // [-π, π]
        let angle = (angle + 2.0 * std::f64::consts::PI) % (2.0 * std::f64::consts::PI);
        let sector =
            ((angle / (2.0 * std::f64::consts::PI)) * self.sectors as f64) as usize % self.sectors;
        self.max_radius[sector] = self.max_radius[sector].max(r);
    }

    /// 各扇区最大半径（长度为 sectors）
    pub fn sector_radii(&self) -> &[f32] {
        &self.max_radius
    }

    /// 方形度 = coverage / 活跃扇区最小半径（1.0 为圆，<1.0 为方形门）
    pub fn squareness(&self) -> Option<f32> {
        let active_min = self
            .max_radius
            .iter()
            .copied()
            .filter(|&r| r > 0.3)
            .fold(f32::INFINITY, f32::min);
        if active_min.is_finite() && active_min > 0.0 {
            Some(self.coverage / active_min)
        } else {
            None
        }
    }

    pub fn reset(&mut self) {
        self.max_radius.fill(0.0);
        self.coverage = 0.0;
    }
}

// ============================ RadiusStats ============================

/// 圆度统计（主流 Circularity Error 定义）
#[derive(Debug, Clone)]
pub struct RadiusStats {
    /// 全推样本数（r > FULL_PUSH）
    circle_n: u64,
    circle_sum: f64,
    /// 静止漂移累计（|r| < DRIFT_THRESHOLD 的样本）
    drift_n: u64,
    drift_sum: f64,
    bins: DirectionBins,
}

/// 判定"全推"的半径阈值
pub const FULL_PUSH_RADIUS: f32 = 0.8;
/// 判定"静止"的半径阈值
pub const DRIFT_THRESHOLD: f32 = 0.1;
/// 圆度有效统计最小样本数（对照 controllertest 的 30 样本门限）
pub const MIN_CIRCLE_SAMPLES: u64 = 30;
/// 圆度/方形度统计用细扇区数（方形门在 8 扇区下区分度不足）
pub const RADIUS_SECTORS: usize = 32;

impl RadiusStats {
    pub fn new(sectors: usize) -> Self {
        Self {
            circle_n: 0,
            circle_sum: 0.0,
            drift_n: 0,
            drift_sum: 0.0,
            bins: DirectionBins::new(sectors),
        }
    }

    pub fn record(&mut self, x: f32, y: f32) {
        let r = (x * x + y * y).sqrt();
        if r > FULL_PUSH_RADIUS {
            self.circle_n += 1;
            self.circle_sum += (f64::from(r) - 1.0).abs();
        }
        if r < DRIFT_THRESHOLD {
            self.drift_n += 1;
            self.drift_sum += f64::from(r);
        }
        self.bins.record(x, y);
    }

    /// Circularity Error：mean(|r - 1|)，样本不足时 None
    pub fn circularity_error(&self) -> Option<f64> {
        if self.circle_n >= MIN_CIRCLE_SAMPLES {
            Some(self.circle_sum / self.circle_n as f64)
        } else {
            None
        }
    }

    /// 已收集的全推样本数（UI 可显示进度）
    pub fn circle_sample_count(&self) -> u64 {
        self.circle_n
    }

    /// 覆盖范围（最大推程比例）
    pub fn coverage(&self) -> f32 {
        self.bins.coverage
    }

    /// 方形度
    pub fn squareness(&self) -> Option<f32> {
        self.bins.squareness()
    }

    /// 静止漂移（中心偏移均值，参考值 >0.10 提示摇杆漂移）
    pub fn center_drift(&self) -> Option<f64> {
        if self.drift_n > 0 {
            Some(self.drift_sum / self.drift_n as f64)
        } else {
            None
        }
    }

    pub fn sector_radii(&self) -> &[f32] {
        self.bins.sector_radii()
    }

    pub fn reset(&mut self) {
        self.circle_n = 0;
        self.circle_sum = 0.0;
        self.drift_n = 0;
        self.drift_sum = 0.0;
        self.bins.reset();
    }
}

// ============================ GamepadAnalyzer ============================

/// 分析器汇总输出（UI 一次读取）
#[derive(Debug, Clone, Default)]
pub struct AnalyzerStats {
    pub interval: IntervalStats,
    /// 左/右摇杆各扇区最大半径
    pub left_sectors: Vec<f32>,
    pub right_sectors: Vec<f32>,
    pub left_circularity: Option<f64>,
    pub right_circularity: Option<f64>,
    pub left_circle_samples: u64,
    pub right_circle_samples: u64,
    pub left_coverage: f32,
    pub right_coverage: f32,
    pub left_squareness: Option<f32>,
    pub right_squareness: Option<f32>,
    pub left_drift: Option<f64>,
    pub right_drift: Option<f64>,
    /// 数据事件率（= 平均速率）与后端报告率
    pub data_hz: Option<f64>,
    pub sample_hz: Option<f64>,
    /// 后端真实报告率（WGI 用 reading timestamp 变化率 / XInput 用 packet 率，
    /// 采集线程每 ~500ms 动态更新；手柄静止时无报告 → None）
    pub report_hz: Option<f64>,
    /// GameInput/GIP 或 Raw Input 统计到的原始报告率（按物理/逻辑设备关联）。
    pub raw_report_hz: Option<f64>,
    /// 丢帧率（1 - 事件数 / 期望采样数），后端不提供报告率时为 None
    pub drop_rate: Option<f64>,
}

/// 单设备事件流分析器（采集线程独占写，UI 只读快照）
pub struct GamepadAnalyzer {
    snapshot: InputSnapshot,
    intervals: PollingStats,
    left_radius: RadiusStats,
    right_radius: RadiusStats,
    /// 左/右摇杆独立轨迹（各自满 cap 后逐出，不互相挤占）
    pub left_history: VecDeque<GamepadHistoryPoint>,
    pub right_history: VecDeque<GamepadHistoryPoint>,
    history_cap: usize,
    /// 轨迹内容版本；采集线程据此避免重复发布未变化的历史。
    history_revision: u64,
    last_event_time: Option<Instant>,
    /// 期望报告率（XInput 提供；gilrs 无 → None）
    expected_hz: Option<f64>,
    /// 动态报告率（take_report_rate 每 ~500ms 刷新）
    report_rate: Option<f64>,
    /// GameInput/GIP 或 Raw Input 原始报告率（采集线程每 ~500ms 刷新）
    raw_report_rate: Option<f64>,
    window_start: Instant,
    window_events: u64,
    sectors: usize,
    /// 记录日志开关（false = 只更新实时快照）
    recording: bool,
    /// 轨迹开关（关闭时不保留历史点，重新开启后从空轨迹开始）
    trail_recording: bool,
    /// 记录关闭时缓存的最后统计（冻结显示，避免 drop_rate 等随挂起时长漂移）
    frozen_stats: Option<AnalyzerStats>,
}

impl GamepadAnalyzer {
    pub fn new(history_cap: usize, sectors: usize, expected_hz: Option<f64>) -> Self {
        let history_cap = history_cap.clamp(1, 8000);
        Self {
            snapshot: InputSnapshot::default(),
            intervals: PollingStats::default(),
            left_radius: RadiusStats::new(RADIUS_SECTORS),
            right_radius: RadiusStats::new(RADIUS_SECTORS),
            left_history: VecDeque::with_capacity(history_cap.min(500)),
            right_history: VecDeque::with_capacity(history_cap.min(500)),
            history_cap,
            history_revision: 0,
            last_event_time: None,
            expected_hz,
            report_rate: None,
            raw_report_rate: None,
            window_start: Instant::now(),
            window_events: 0,
            sectors,
            recording: true,
            trail_recording: true,
            frozen_stats: None,
        }
    }

    /// 调整每侧摇杆的历史上限；缩小时立即丢弃最旧数据。
    pub fn set_history_cap(&mut self, history_cap: usize) {
        let history_cap = history_cap.clamp(1, 8000);
        if self.history_cap == history_cap {
            return;
        }
        self.history_cap = history_cap;
        while self.left_history.len() > history_cap {
            self.left_history.pop_front();
        }
        while self.right_history.len() > history_cap {
            self.right_history.pop_front();
        }
        self.history_revision = self.history_revision.wrapping_add(1);
    }

    /// 处理一个后端事件（now 为本批事件的统一到达时刻）
    pub fn on_event(&mut self, event: &BackendEvent, now: Instant) {
        // 快照更新（实时状态：记录日志关闭时也保持）
        self.apply_snapshot(event, now);

        // 记录日志关闭：不更新统计/轨迹
        if !self.recording {
            return;
        }

        // 事件间隔统计（仅记录 >0 的间隔，同批事件间隔为 0 自动丢弃）
        if let Some(last) = self.last_event_time {
            let dt_us = now.duration_since(last).as_micros() as f64;
            self.intervals.record_interval_us(dt_us);
        }
        self.last_event_time = Some(now);

        self.window_events += 1;

        if let BackendEvent::AxisChanged { axis, .. } = event {
            match axis {
                Axis::LeftX | Axis::LeftY => {
                    let (x, y) = (self.snapshot.axes[0], self.snapshot.axes[1]);
                    self.left_radius.record(x, y);
                    if self.trail_recording {
                        self.push_left(now, x, y);
                    }
                }
                Axis::RightX | Axis::RightY => {
                    let (x, y) = (self.snapshot.axes[2], self.snapshot.axes[3]);
                    self.right_radius.record(x, y);
                    if self.trail_recording {
                        self.push_right(now, x, y);
                    }
                }
            }
        }
    }

    /// 快照更新（实时状态，与统计/轨迹记录分离）
    fn apply_snapshot(&mut self, event: &BackendEvent, now: Instant) {
        match event {
            BackendEvent::AxisChanged { axis, value, .. } => {
                let i = axis.index();
                self.snapshot.axes[i] = *value;
                self.snapshot.packet_count += 1;
                self.snapshot.last_event = now;
            }
            BackendEvent::ButtonChanged {
                button,
                pressed,
                value,
                ..
            } => {
                match button {
                    ButtonIdx::LeftTrigger => {
                        self.snapshot.triggers[0] = *value;
                    }
                    ButtonIdx::RightTrigger => {
                        self.snapshot.triggers[1] = *value;
                    }
                    _ => {
                        let i = button.index();
                        self.snapshot.buttons[i].is_pressed = *pressed;
                        self.snapshot.buttons[i].value = *value;
                    }
                }
                self.snapshot.packet_count += 1;
                self.snapshot.last_event = now;
            }
            BackendEvent::Connected(_)
            | BackendEvent::Disconnected(_)
            | BackendEvent::PowerChanged { .. } => {
                // 连接状态由 manager 处理，分析器只关心数据事件
            }
        }
    }

    /// 设置记录开关（false = 只更新实时快照，不记录统计/轨迹）
    pub fn set_recording(&mut self, recording: bool) {
        if self.recording == recording {
            return;
        }
        self.recording = recording;
        // 开关切换时断开间隔链，避免恢复时产生超大间隔
        self.last_event_time = None;
        if !recording {
            // 首次关闭时冻结当前统计，之后保持显示关闭前的值
            self.frozen_stats = Some(self.compute_stats());
        } else {
            self.frozen_stats = None;
        }
    }

    /// 设置轨迹记录开关；关闭或重新开启时都从空轨迹开始，避免显示切换前的旧点。
    pub fn set_trail_recording(&mut self, enabled: bool) {
        if self.trail_recording == enabled {
            return;
        }
        self.trail_recording = enabled;
        self.left_history.clear();
        self.right_history.clear();
        self.history_revision = self.history_revision.wrapping_add(1);
    }

    fn push_left(&mut self, now: Instant, x: f32, y: f32) {
        Self::push_side(
            &mut self.left_history,
            self.history_cap,
            self.window_start,
            now,
            x,
            y,
        );
        self.history_revision = self.history_revision.wrapping_add(1);
    }

    fn push_right(&mut self, now: Instant, x: f32, y: f32) {
        Self::push_side(
            &mut self.right_history,
            self.history_cap,
            self.window_start,
            now,
            x,
            y,
        );
        self.history_revision = self.history_revision.wrapping_add(1);
    }

    fn push_side(
        hist: &mut VecDeque<GamepadHistoryPoint>,
        cap: usize,
        window_start: Instant,
        now: Instant,
        x: f32,
        y: f32,
    ) {
        if hist.len() >= cap {
            hist.pop_front();
        }
        hist.push_back(GamepadHistoryPoint {
            timestamp: now.duration_since(window_start).as_micros() as u64,
            position: (x, y),
        });
    }

    /// 更新后端动态报告率（采集线程每 ~500ms 调用）
    pub fn set_report_rate(&mut self, hz: Option<f64>) {
        self.report_rate = hz;
    }

    /// 更新 GameInput/GIP 或 Raw Input 原始报告率。
    pub fn set_raw_report_rate(&mut self, hz: Option<f64>) {
        self.raw_report_rate = hz;
    }

    /// 最新快照引用
    pub fn snapshot(&self) -> &InputSnapshot {
        &self.snapshot
    }

    /// 当前轨迹版本。仅在轨迹内容发生变化或被清空时递增。
    pub fn history_revision(&self) -> u64 {
        self.history_revision
    }

    /// 汇总统计输出（记录关闭时返回冻结值，保证 UI 停止记录后数据不消失）
    pub fn stats(&mut self) -> AnalyzerStats {
        if !self.recording {
            if let Some(frozen) = &self.frozen_stats {
                return frozen.clone();
            }
            let s = self.compute_stats();
            self.frozen_stats = Some(s.clone());
            return s;
        }
        let s = self.compute_stats();
        self.frozen_stats = Some(s.clone());
        s
    }

    /// 计算当前统计（不缓存）
    fn compute_stats(&self) -> AnalyzerStats {
        let interval = self.intervals.snapshot();
        let data_hz = interval.avg_rate_hz;

        // 丢帧率：仅当后端提供期望报告率时计算
        let drop_rate = match self.expected_hz {
            Some(hz) if hz > 0.0 => {
                let elapsed = self.window_start.elapsed().as_secs_f64();
                let expected = (elapsed * hz).max(1.0);
                Some((1.0 - self.window_events as f64 / expected).clamp(0.0, 1.0))
            }
            _ => None,
        };

        AnalyzerStats {
            interval,
            left_sectors: self.left_radius.sector_radii().to_vec(),
            right_sectors: self.right_radius.sector_radii().to_vec(),
            left_circularity: self.left_radius.circularity_error(),
            right_circularity: self.right_radius.circularity_error(),
            left_circle_samples: self.left_radius.circle_sample_count(),
            right_circle_samples: self.right_radius.circle_sample_count(),
            left_coverage: self.left_radius.coverage(),
            right_coverage: self.right_radius.coverage(),
            left_squareness: self.left_radius.squareness(),
            right_squareness: self.right_radius.squareness(),
            left_drift: self.left_radius.center_drift(),
            right_drift: self.right_radius.center_drift(),
            data_hz,
            sample_hz: self.expected_hz,
            report_hz: self.report_rate,
            raw_report_hz: self.raw_report_rate,
            drop_rate,
        }
    }

    /// 清空历史与统计（UI"清空历史"按钮）
    pub fn reset(&mut self) {
        self.left_history.clear();
        self.right_history.clear();
        self.history_revision = self.history_revision.wrapping_add(1);
        self.left_radius.reset();
        self.right_radius.reset();
        self.intervals.clear();
        self.window_start = Instant::now();
        self.window_events = 0;
        self.frozen_stats = None;
    }

    pub fn sectors(&self) -> usize {
        self.sectors
    }
}

// ============================ 单元测试 ============================

#[cfg(test)]
mod tests {
    use super::*;

    fn approx(a: f64, b: f64, tol: f64) -> bool {
        (a - b).abs() <= tol
    }

    /// 1) 已知间隔序列：avg/min/max/rate 计算正确
    #[test]
    fn interval_stats_known_sequence() {
        let mut s = PollingStats::new(500);
        // 4 个间隔：1000, 2000, 3000, 4000 us → avg 2500, min 1000, max 4000
        for us in [1000.0, 2000.0, 3000.0, 4000.0] {
            s.record_interval_us(us);
        }
        let out = s.snapshot();
        assert!(approx(out.avg_interval_us.unwrap(), 2500.0, 1e-6));
        assert!(approx(out.min_interval_us.unwrap(), 1000.0, 1e-6));
        assert!(approx(out.max_interval_us.unwrap(), 4000.0, 1e-6));
        // 400Hz 平均
        assert!(approx(out.avg_rate_hz.unwrap(), 400.0, 1e-3));
        assert!(approx(out.min_rate_hz.unwrap(), 250.0, 1e-3));
        assert!(approx(out.max_rate_hz.unwrap(), 1000.0, 1e-3));
    }

    /// 2) 空窗口 → 全部 None（无 NaN/Inf）
    #[test]
    fn interval_stats_empty_is_none() {
        let s = PollingStats::new(500);
        let out = s.snapshot();
        assert!(out.avg_interval_us.is_none());
        assert!(out.avg_rate_hz.is_none());
        assert!(out.p99_us.is_none());
    }

    /// 3) 窗口滚动：超过 window 后旧样本被丢弃
    #[test]
    fn interval_stats_window_rolls() {
        let mut s = PollingStats::new(10);
        // 先灌入 10 个 100us，再灌入 10 个 10000us
        for _ in 0..10 {
            s.record_interval_us(100.0);
        }
        for _ in 0..10 {
            s.record_interval_us(10000.0);
        }
        let out = s.snapshot();
        assert_eq!(s.len(), 10);
        assert!(approx(out.avg_interval_us.unwrap(), 10000.0, 1e-6));
        assert!(approx(out.min_interval_us.unwrap(), 10000.0, 1e-6));
    }

    /// 4) 分位数近似：均匀分布 1..=100 → P50≈50, P95≈95（直方图容差 ±6）
    #[test]
    fn interval_stats_percentiles() {
        let mut s = PollingStats::new(500);
        for i in 1..=100u32 {
            s.record_interval_us(f64::from(i) * 100.0);
        }
        let out = s.snapshot();
        let p50 = out.p50_us.unwrap();
        let p95 = out.p95_us.unwrap();
        assert!((p50 - 5000.0).abs() <= 600.0, "P50 = {p50} 应接近 5000");
        assert!((p95 - 9500.0).abs() <= 600.0, "P95 = {p95} 应接近 9500");
        assert!(out.p99_us.unwrap() <= 10000.0 + 600.0);
    }

    /// 5) 非法间隔（0/负/NaN/Inf）被丢弃，不 panic
    #[test]
    fn interval_stats_rejects_invalid() {
        let mut s = PollingStats::new(500);
        s.record_interval_us(0.0);
        s.record_interval_us(-5.0);
        s.record_interval_us(f64::NAN);
        s.record_interval_us(f64::INFINITY);
        assert!(s.is_empty());
        s.record_interval_us(1000.0);
        assert_eq!(s.len(), 1);
        assert!(s.snapshot().avg_interval_us.is_none()); // 少于 2 样本
    }

    /// 6) 方向分桶：0° 在扇区 0（正右），45° 在扇区 1
    #[test]
    fn direction_bins_uniform_sectors() {
        let mut bins = DirectionBins::new(8);
        // 45° 方向 (0.707, 0.707)：atan2 = π/4 → 扇区 1
        let diagonal = std::f32::consts::FRAC_1_SQRT_2;
        bins.record(diagonal, diagonal);
        let radii = bins.sector_radii();
        assert!(
            approx(radii[1] as f64, 1.0, 1e-3),
            "45° 方向应落入扇区 1，实际扇区半径: {:?}",
            radii
        );
        assert!(bins.coverage > 0.99 && bins.coverage <= 1.0001);
        // 正 x 方向 (1.0, 0.0) 必须落在扇区 0 且半径 1.0
        let mut bins2 = DirectionBins::new(8);
        bins2.record(1.0, 0.0);
        assert!(approx(bins2.sector_radii()[0] as f64, 1.0, 1e-6));
        assert!(bins2.sector_radii().iter().skip(1).all(|&r| r == 0.0));
        // 纯负 y（正下，屏幕朝下为正？此处 y+ 向上约定，-y 即下方）：atan2(-1,0)=-π/2 → 扇区 6
        let mut bins3 = DirectionBins::new(8);
        bins3.record(0.0, -1.0);
        assert!(approx(bins3.sector_radii()[6] as f64, 1.0, 1e-6));
    }

    /// 7) 圆运动 → Circularity ≈ 0；方形运动 → Squareness > 1
    #[test]
    fn radius_circle_vs_square() {
        // 圆：半径恒为 1.0
        let mut circle = RadiusStats::new(RADIUS_SECTORS);
        for i in 0..360 {
            let a = f64::from(i) * std::f64::consts::PI / 180.0;
            circle.record(a.cos() as f32, a.sin() as f32);
        }
        let err = circle.circularity_error().unwrap();
        assert!(err < 0.001, "circle error = {err}");

        // 方形门：沿 45° 对角线推满（r = 1.414），圆度误差大
        let mut square = RadiusStats::new(RADIUS_SECTORS);
        for i in 0..360 {
            let a = f64::from(i) * std::f64::consts::PI / 180.0;
            let (cx, cy) = (a.cos() as f32, a.sin() as f32);
            // XInput 方形门：clamp 到 [-1,1]^2 边界
            let scale = 1.0 / (cx.abs().max(cy.abs()).max(1e-6));
            square.record(cx * scale, cy * scale);
        }
        let err = square.circularity_error().unwrap();
        assert!(err > 0.05, "square error should be large, got {err}");
        assert!(
            square.squareness().unwrap() > 1.25,
            "squareness = {}",
            square.squareness().unwrap()
        );
    }

    /// 8) 最小样本门限：少于 30 个全推样本 → None
    #[test]
    fn radius_min_samples_gate() {
        let mut r = RadiusStats::new(8);
        for i in 0..10 {
            let a = f64::from(i * 36) * std::f64::consts::PI / 180.0;
            r.record(a.cos() as f32, a.sin() as f32); // r = 1.0 > 0.8
        }
        assert!(r.circularity_error().is_none());
        assert_eq!(r.circle_sample_count(), 10);
    }

    /// 9) 分析器：无事件 → 全 None；事件流 → 统计逐渐成形
    #[test]
    fn analyzer_end_to_end() {
        let mut a = GamepadAnalyzer::new(200, 8, Some(250.0));
        let now = Instant::now();
        // 连接事件 + 30 次圆周运动（间隔 4ms，250Hz 期望）
        a.on_event(
            &BackendEvent::Connected(crate::types::DeviceDescriptor {
                id: 0,
                name: "test".into(),
                vendor_id: None,
                product_id: None,
                interface_vendor_id: None,
                interface_product_id: None,
                guid: "".into(),
                is_standard: true,
                power: crate::types::PowerInfo::default(),
            }),
            now,
        );
        for i in 0..120 {
            let t = now + std::time::Duration::from_micros(i * 4000);
            let ang = (i % 360) as f64 * std::f64::consts::PI / 180.0;
            let (x, y) = (ang.cos() as f32, ang.sin() as f32);
            a.on_event(
                &BackendEvent::AxisChanged {
                    device: 0,
                    axis: Axis::LeftX,
                    value: x,
                },
                t,
            );
            a.on_event(
                &BackendEvent::AxisChanged {
                    device: 0,
                    axis: Axis::LeftY,
                    value: y,
                },
                t,
            );
        }
        let s = a.stats();
        // 间隔约 4000us（同批双事件间隔为 0 被丢弃）
        let avg = s.interval.avg_interval_us.unwrap();
        assert!((avg - 4000.0).abs() < 100.0, "avg interval {avg}");
        // 数据率 ≈ 250Hz
        assert!((s.data_hz.unwrap() - 250.0).abs() < 20.0);
        // 圆度误差接近 0（半径恒 1）
        assert!(s.left_circularity.unwrap() < 0.05);
        // 快照轴值：最后一组事件为 i=119，角度 119°
        let last_ang = 119.0_f64 * std::f64::consts::PI / 180.0;
        let (ex, ey) = (last_ang.cos() as f32, last_ang.sin() as f32);
        assert!(approx(f64::from(a.snapshot().axes[0]), f64::from(ex), 0.05));
        assert!(approx(f64::from(a.snapshot().axes[1]), f64::from(ey), 0.05));
        // 轨迹：左摇杆 120 点（右摇杆未动，独立队列不受影响）
        assert!(a.left_history.len() >= 60);
        assert!(a.right_history.is_empty());
    }

    /// 10) 时钟回拨模拟：负间隔不 panic，统计仍可用
    #[test]
    fn analyzer_clock_rollback_safe() {
        let mut a = GamepadAnalyzer::new(200, 8, None);
        let now = Instant::now();
        for (i, dt) in [(0i64, 4000i64), (1, 4000), (2, -8000), (3, 4000)] {
            let t = now + std::time::Duration::from_micros(if dt < 0 { 0 } else { dt * i } as u64);
            a.on_event(
                &BackendEvent::AxisChanged {
                    device: 0,
                    axis: Axis::LeftX,
                    value: 0.5,
                },
                t,
            );
        }
        let s = a.stats();
        assert!(s.interval.avg_interval_us.unwrap() > 0.0);
    }
    /// 11) 记录日志关闭：快照照常更新，统计/轨迹冻结
    #[test]
    fn analyzer_recording_off_freezes_stats() {
        let mut a = GamepadAnalyzer::new(200, 8, None);
        let now = Instant::now();
        let ev = |x: f32| BackendEvent::AxisChanged {
            device: 0,
            axis: Axis::LeftX,
            value: x,
        };
        // 记录阶段（3 个事件 = 2 个间隔，满足 PollingStats 最少样本）
        a.on_event(&ev(0.1), now);
        a.on_event(&ev(0.2), now + std::time::Duration::from_millis(4));
        a.on_event(&ev(0.3), now + std::time::Duration::from_millis(8));
        let s1 = a.stats();
        assert!(s1.interval.avg_interval_us.is_some());

        // 关闭记录：事件仍更新快照，但不记录间隔/轨迹/统计
        a.set_recording(false);
        a.on_event(&ev(0.8), now + std::time::Duration::from_millis(40));
        assert_eq!(a.snapshot().axes[0], 0.8);
        let s2 = a.stats();
        assert_eq!(s2.interval.avg_interval_us, s1.interval.avg_interval_us);
        assert_eq!(s2.data_hz, s1.data_hz);

        // 恢复记录后间隔链断开（无超大间隔污染）：再发 2 个事件
        a.set_recording(true);
        a.on_event(&ev(0.9), now + std::time::Duration::from_millis(44));
        a.on_event(&ev(1.0), now + std::time::Duration::from_millis(48));
        let s3 = a.stats();
        let avg = s3.interval.avg_interval_us.unwrap();
        assert!(avg < 10000.0, "恢复后出现污染间隔: {avg}");
    }

    #[test]
    fn analyzer_trail_recording_off_starts_fresh_when_enabled() {
        let mut a = GamepadAnalyzer::new(32, 8, None);
        let now = Instant::now();
        let axis = |value: f32| BackendEvent::AxisChanged {
            device: 0,
            axis: Axis::LeftX,
            value,
        };

        a.on_event(&axis(0.2), now);
        assert_eq!(a.left_history.len(), 1);

        a.set_trail_recording(false);
        a.on_event(&axis(0.4), now + std::time::Duration::from_millis(4));
        assert!(a.left_history.is_empty());

        a.set_trail_recording(true);
        assert!(a.left_history.is_empty());
        a.on_event(&axis(0.8), now + std::time::Duration::from_millis(8));
        assert_eq!(a.left_history.len(), 1);
        assert_eq!(a.left_history[0].position.0, 0.8);
    }

    #[test]
    fn analyzer_history_revision_only_tracks_history_changes() {
        let mut analyzer = GamepadAnalyzer::new(32, 8, None);
        let now = Instant::now();
        assert_eq!(analyzer.history_revision(), 0);

        analyzer.on_event(
            &BackendEvent::ButtonChanged {
                device: 0,
                button: ButtonIdx::A,
                pressed: true,
                value: 1.0,
            },
            now,
        );
        assert_eq!(analyzer.history_revision(), 0);

        analyzer.on_event(
            &BackendEvent::AxisChanged {
                device: 0,
                axis: Axis::LeftX,
                value: 0.5,
            },
            now,
        );
        assert_eq!(analyzer.history_revision(), 1);

        analyzer.reset();
        assert_eq!(analyzer.history_revision(), 2);
    }

    #[test]
    fn analyzer_history_cap_can_grow_and_shrink() {
        let mut analyzer = GamepadAnalyzer::new(600, 8, None);
        let now = Instant::now();
        for i in 0..550 {
            analyzer.on_event(
                &BackendEvent::AxisChanged {
                    device: 0,
                    axis: Axis::LeftX,
                    value: i as f32 / 550.0,
                },
                now + std::time::Duration::from_micros(i),
            );
        }
        assert_eq!(analyzer.left_history.len(), 550);

        analyzer.set_history_cap(100);
        assert_eq!(analyzer.left_history.len(), 100);
        assert_eq!(analyzer.history_revision(), 551);
    }
}
