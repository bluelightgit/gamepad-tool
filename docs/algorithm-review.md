# 统计算法审查报告：polling rate / 圆误差 / 方向统计

> 审查对象：主分支 master `gamepad_util.rs` + `math_util.rs`（Tauri 版），以及当前分支 `gamepad.rs` 的性能统计
> 结论：**三个算法均存在实质缺陷，主分支的统计展示数据不完全可信，P1 阶段应以修正后的算法重写并配单元测试**

---

## 1. 轮询率统计 `MathUtil::calc_frequency`（master/src-tauri/src/util/math_util.rs）

### 现状代码

```rust
pub fn calc_frequency<T: PartialEq>(&mut self, logs: &Vec<(i64, T)>) -> Option<(f64, f64, f64, f64)> {
    let mut sum: f64 = 0.0;
    let mut valid_count: u64 = 0;
    logs.windows(2)
        .filter(|pair| {pair[1].0 > self.latest_time })   // ← latest_time 恒为 0（更新代码被注释）
        .for_each(|pair| {
            if &log.1 == &prev_log.1 { return; }           // 窗口内去重（与 record() 重复）
            let delta = (log.0 - prev_log.0) as f64;
            sum += delta; valid_count += 1;
            if delta < self.min { self.min = delta; }
            if delta > self.max { self.max = delta; }       // ← min/max 全局累积，永不重置
        });
    let avg_interval: f64 = sum / valid_count as f64;       // ← valid_count=0 时 0/0 = NaN
    Some((
        MICROSECOND / avg_interval,   // avg rate
        MICROSECOND / self.max,       // ← self.max 初始 0.0 → 1e6/0 = Inf
        MICROSECOND / self.min,       // ← self.min 初始 f64::MAX → ≈0
        avg_interval / MILLISECOND,
    ))
}
```

### 问题清单

| # | 问题 | 严重度 | 影响 |
|---|---|---|---|
| F1 | **`latest_time` 从不更新**（赋值被注释），`.filter()` 恒真 | 中 | 该"窗口过滤"逻辑形同虚设，要么删除要么正确实现 |
| F2 | **`min`/`max` 全局累积不重置**。min 单调不增、max 单调不减，而 avg 只统计当前传入窗口 → **avg 与 min/max 语义不一致** | **高** | 运行越久 `min_rate` 越小、`max_rate` 越大，永远不回到正常范围；展示的"最值"是**全会话极值**而非当前状态 |
| F3 | `valid_count == 0` 时 `sum / 0.0 = NaN`，且 `max == 0` 时 `1e6/0 = Inf` | 高 | 静止/异常场景下前端显示 NaN/Inf，无保护 |
| F4 | **指标语义**："去重后相邻间隔"统计的是**手柄数据变化率**，不是采集频率。静止时无新日志，显示的是"最后一次活动时的值" | 中 | 用户会误解"轮询率"含义；建议拆分两个指标（见 §4） |
| F5 | 每 100 条 `logs.windows(2)` **全量重算 O(n)**（n≤2000），且 `logs.drain(0..=100)` 是 off-by-one（删 101 条留 1 条），虽无碍但窗口逻辑混乱 | 低 | 可改为增量 O(新增条数) |

### 修正方案（设计原则见 §4）

```rust
/// 滑动窗口统计：只处理新增采样段，min/max 随窗口滚动
pub struct PollingStats {
    /// 滑动窗口内的最近间隔（VecDeque，上限 N=500）
    recent_intervals: VecDeque<f64>,
    /// 上一采样点（用于增量计算）
    last: Option<Sample>,
}
impl PollingStats {
    pub fn on_sample(&mut self, s: Sample) {
        if let Some(prev) = &self.last {
            if s.xyxy != prev.xyxy {              // 有效数据（可配死区阈值，见 §4.2）
                let dt = (s.timestamp - prev.timestamp) as f64;
                if dt > 0 {                        // 除零保护
                    self.recent_intervals.push_back(dt);
                    if self.recent_intervals.len() > WINDOW { self.recent_intervals.pop_front(); }
                }
            }
        }
        self.last = Some(s);
    }
    pub fn result(&self) -> Option<RateResult> {
        let n = self.recent_intervals.len();
        if n == 0 { return None; }
        let avg = self.recent_intervals.iter().sum::<f64>() / n as f64;
        let min = self.recent_intervals.iter().cloned().fold(f64::INFINITY, f64::min);
        let max = self.recent_intervals.iter().cloned().fold(0.0, f64::max);
        Some(RateResult {
            avg_hz: 1_000_000.0 / avg,
            min_hz: 1_000_000.0 / max,
            max_hz: 1_000_000.0 / min,
            avg_interval_ms: avg / 1_000.0,
        })
    }
}
```

要点：窗口内极值 → avg/min/max 语义一致；`None` 替代 NaN/Inf；增量 O(1)。

---

## 2. 方向分桶 `Direction`（master/src-tauri/src/util/gamepad_util.rs）

### 现状代码

```rust
const DEFAULT_DIR_PRECISION: u32 = 0;   // 注释意图：8方向

fn new(val: f64, precision: u32) -> Direction {
    let int_part = val.trunc() as i64;
    let factor = 10u64.pow(precision);           // precision=0 → factor=1
    let frac_part = (val.fract().abs() * factor as f64).round() as u64;
    Direction { int_part, frac_part, precision }
}
// 调用处：Direction::new(atan2(y, x), 0)
```

### 问题清单

| # | 问题 | 严重度 | 影响 |
|---|---|---|---|
| D1 | **分桶方式错误**：`atan2` 值域 [-π, π]，`precision=0` 时桶边界落在**整数±0.5 弧度**处 → 实际是约 12~13 个**非均匀**桶（0.36~0.64 rad 不等），与"8 方向"意图完全不符 | **高** | 方向统计结果无意义；例如 0°~28.6° 与 0°~57° 可能落入不同桶 |
| D2 | `precision` 含义混乱：注释说是"小数精度"，却被当"方向数量"用 | 中 | 可读性/可维护性差 |
| D3 | **负角度对称性**：`atan2(-y, x)` 与 `atan2(y, -x)` 可能落入不同对称桶（取决于桶网格偏移），左右摇杆对称性无法保证 | 中 | 左/右误差对比失真 |

### 修正方案

```rust
/// 将 [-π, π) 均匀分为 N 个扇区（默认 8），桶号 0..N
fn direction_bucket(angle_rad: f64, n: u32) -> u32 {
    let width = std::f64::consts::TAU / n as f64;          // 每扇区弧度
    (((angle_rad + std::f64::consts::PI) / width) as i64).rem_euclid(n as i64) as u32
}
// 例：8 方向 → 桶中心角 = bucket * 45° - 180° + 22.5°
```

若要做"方向 + 精度"两级统计（如 8 主方向 + 每方向内细粒度），分桶函数与精度参数分离，方向数显式传入。

---

## 3. 圆误差 `calc_avg_error`（master/src-tauri/src/util/gamepad_util.rs）与主流方案对比

> 已调研主流手柄测试工具（controllertest.io / controllertestonline.com / devutl.com / gamepad-tester.net），结论：**主分支的定义与业界主流做法完全不同，不能沿用**。

### 主流定义（业界通用：Circularity Error 圆度误差）

推满摇杆、匀速转一圈后，统计所有采样点相对理想单位圆的偏差：

```text
error = (1/n) · Σ |√(xᵢ² + yᵢ²) − 1| × 100%      // 归一化后相对单位圆的平均绝对偏差
// 变体：相对轨迹自身平均半径（纯形状指标，消除覆盖不足干扰）
error_shape = (1/n) · Σ |rᵢ − mean(r)| × 100%
```

- **评级参考**：<5% 优秀；5~10% 良好；>15% 存在可见精度问题
- **配套指标**：`coverage`（最大可达半径比例）、`quadrant error`（分象限/分方向桶误差，用于定位磨损位置）、`flat spots`/方形门检测（XInput 摇杆常见的方形行程在 45° 处半径突增）
- 关键要点：**所有采样点全量参与平均**，不取每方向峰值；分桶只用于"哪里的误差大"定位，不影响总误差

### 主分支现状代码

```rust
fn calc_avg_error<T>(dir_bin: &HashMap<T, f32>) -> f64 {
    let length = dir_bin.len();
    let n = if length == 0 { 1 } else { length } as f64;
    let sum = dir_bin.iter().map(|(_, v)| v).sum::<f32>() as f64;
    (1.0f64 - ((sum / n) / MAX_R)).abs()
}
// dir_bin: HashMap<Direction, f32>，value 为该方向出现的"最大半径"（0~32767）
```

### 问题清单

| # | 问题 | 严重度 | 影响 |
|---|---|---|---|
| E1 | **指标语义错误**：`1 - 有数据方向的平均最大半径占比` 衡量的是"行程利用度"，不是圆误差。只推右摇杆（单方向）时，`n=1, sum≈32767` → error≈0，看似"完美"，实际轨迹根本不成圆 | **高** | 核心卖点指标失真 |
| E2 | **未覆盖方向不惩罚**：圆周测试中没转到的方向不进入 `len`，缺口的惩罚为零 | 高 | 半圆/单方向轨迹误差也为 0 |
| E3 | **用"每方向峰值"代表该方向**：一个方向只要 1 次碰到满行程就算完美，忽略该方向 99% 时间的实际半径分布 | 中 | 高估准确性 |
| E4 | 无除零保护（`length==0` 时 n 强置 1，误差强置 1.0） | 低 | 语义未文档化 |

### 修正方案（对齐主流）

```rust
/// 圆度误差：相对理想单位圆的平均绝对偏差（推满转圈场景，归一化后）
fn circularity_error(samples: &[Vec2]) -> Option<f64> {
    if samples.len() < MIN_SAMPLES { return None; }   // 样本不足不展示，避免误判
    Some(samples.iter().map(|p| (p.length() - 1.0).abs())
                .sum::<f64>() / samples.len() as f64)
}

/// 象限/方向桶误差：按桶分组分别计算 circularity error → 定位磨损/机械问题方位
fn quadrant_errors(samples: &[Vec2], n_buckets: u32) -> Vec<f64>;

/// 行程覆盖：最大半径比例（反映能否推满）+ 每方向平均半径
fn coverage(samples: &[Vec2]) -> f64;

/// 方形门检测（可选，P2+）：极坐标下 r(θ) 峰谷比，=1 纯圆，>1 偏方形（XInput 常见）
fn squareness(r_theta: &[f64]) -> f64;
```

- 只对"推满转圈"的有效样本（半径 > 0.8 阈值）计算，避免中心低速区噪声干扰
- 分桶仅用于定位，总误差用全量点；`coverage` 与 `circularity_error` 分离展示

---

## 4. 当前分支 `gamepad.rs` 性能统计的问题（与上相关，一并修正）

| # | 问题 | 影响 |
|---|---|---|
| P1 | **时间戳用 `SystemTime::now()`（非单调时钟）**：`gamepad_xinput.rs::extract_gamepad_state` 用 UNIX_EPOCH 微秒；NTP 同步/手动改时间 → 间隔跳变甚至负值 | 统计失真 |
| P2 | 统计在 **UI 线程** 的 `update()` 里每 8ms **全量遍历 2000 条历史** O(n) 计算，与"采集与渲染解耦"的新架构冲突 | 应移到采集线程，增量计算 |
| P3 | 无去重 → 统计的是"UI 更新间隔"（8ms）而非"手柄数据变化率" | 语义错误 |
| P4 | `drop_rate` 字段**从未计算**（主分支也没有） | 前端空转显示 0 |
| P5 | 无除零保护（min_interval=0 → Inf） | 同 F3 |

---

## 5. 统一统计模块设计（P1 阶段落地目标）

```
src/stats.rs   （新模块，替代散落在 gamepad.rs / gamepad_xinput.rs 的统计逻辑）
├── PollingStats       # 滑动窗口轮询率（§1 修正版，增量 O(1)）
├── DirectionBins      # 均匀 N 扇区方向统计（§2 修正版，每方向维护 RadiusStats）
├── RadiusStats        # 每方向半径的 count/sum/sumsq/min/max（均值+方差，无需存全量）
├── GamepadAnalyzer    # 组合三者，按设备维护；采集线程每采样调用 on_sample()
│                       # 每 N 次采样（如 100）产出 RateResult + CoverageResult + CircleError
└── 输出：RateResult { avg_hz, min_hz, max_hz, avg_interval_ms, drop_rate }
          CircleStats { coverage_ratio, mean_r_ratio, cv_l, cv_r }   // 左/右摇杆分开
```

关键决策点（需要你确认）：
1. **drop_rate 定义**：建议 `1 - 有效数据点数 / 期望采样点数`（期望 = 窗口时间 / 目标采样间隔），能反映"采集链路丢数据"；也可定义为"间隔 > 2×目标间隔 的占比"
2. **"轮询率"对外展示语义**：建议 UI 显示两个值 —— `sample_hz`（原始采样率，反映采集线程调度）与 `data_hz`（去重后有效数据率，反映手柄真实上报），避免混淆
3. 单调时钟：采集线程内用 `Instant` 相对基准时间戳（主分支 `memo.instant.elapsed()` 的思路，保留）

## 7. 值得新增采集/计算的指标（调研主流工具后的增量价值）

已调研 devutl.com / controllertest.io / gamepad-tester.net / JoyShockTester 生态，以下指标有实际诊断价值且实现成本可控：

| 指标 | 定义 | 诊断价值 | 实现成本 | 优先级 |
|---|---|---|---|---|
| **轮询间隔分布**（P50/P95/P99 + stddev） | 间隔的分位数，替代裸 min/max | 轮询抖动（连接稳定性）：蓝牙手柄 P99 会显著增大 | 低（滑窗内排序/分位数） | **P1** |
| **静止抖动 jitter** | 摇杆静止时同位置坐标的方差/极差 | 摇杆老化/电位器噪声，早期漂移信号 | 低（静止采样窗口统计） | P1 |
| **回中偏移 drift** | 松手后位置距中心距离（含方向） | 漂移检测（devutl 参考：±0.05 正常，>0.10 即漂移） | 低 | P1 |
| **实际死区测量** | 从中心到首个非零响应的距离（各方向） | 内死区真实值，校准用 | 中（需引导式推杆） | P2 |
| **方向停留时间** | 各方向桶累计时间占比 | 主分支 direction_bins 已有数据结构但从未展示 | 低 | P2 |
| **按键事件计数/频率** | 每键按下次数、最快连按间隔 | 接触不良/连发检测 | 低 | P2 |
| **XInput dwPacketNumber 变化率** | 包序号递增频率 = 手柄真实上报节律 | 测真实上报率而非采集率 | 低 | P1 |
| **轴/扳机线性度** | 均匀推杆时采样分布均匀性（分桶计数偏差） | 电位器非线性响应 | 中 | P3 |

优先级说明：P1 只加成本低、信息量高的指标（间隔分位数、jitter、drift、packet 率）；死区测量和线性度需要引导式 UI（用户按提示操作），放 P2/P3 与 UI 一起做。

## 8. 单元测试用例建议（写入 P1 验收）

- 已知间隔序列 → 断言 avg/min/max/interval 精确值
- 静止（全重复）→ 断言返回 None（不出现 NaN/Inf）
- 窗口滚动 → 断言 min/max 随窗口正确收缩（回归 F2）
- 方向分桶：0°、45°、90°、-45°、179°、-179° → 断言均匀落入 8 桶（回归 D1）
- 圆误差：纯单方向 vs 全方向满行程 vs 半圆 → 断言 coverage/circle_error 符合直觉（回归 E1/E2）
- 时间戳跳变（模拟 NTP 回拨）→ 断言不 panic、结果合理（回归 P1）
- 大数稳定性：2000 条采样下 f64 误差可接受（回归精度）
