# Gamepad Tool 重构规划

> 目标：兼容更多输入 + 用 Slint 完整实现主分支（master）界面的全部功能
> 状态：**P1 已交付（编码完成、测试通过、双后端可运行）；P3 UI 主体已完成**（2026-07-31）

---

## 0. 当前进度与代码结构（2026-07-31）

### 已交付（P1 + P3 主体）

| 项 | 状态 |
|---|---|
| 输入层 | ✅ **WGI 直连（默认，无 8ms 采样上限/无 4 槽限制/按钮映射正确）** + gilrs（SDL 映射，支持非 Xbox）+ XInput（运行时 `--backend` 切换） |
| 线程模型 | ✅ 采集线程（1ms 轮询事件流）+ Arc\<RwLock\> 共享快照 + UI 16ms 只读 |
| 统计模块 | ✅ src/stats.rs 增量 O(1)：轮询率（含 P50/P95/P99）、8 扇区方向、圆度误差、coverage、squareness、静止漂移、丢帧率 |
| 单元测试 | ✅ 11 个全部通过（含 NTP 回滚、窗口滚动、分位数、方形门、记录冻结） |
| 编译 | ✅ 0 警告（含 debug_virtual_pad feature） |
| UI | ✅ 16 按钮带进度条、摇杆轨迹（点带渐隐）+死区内外圈、6+ 统计卡、热插拔、无手柄/错误横幅、设置面板（帧率/日志/死区/记录）全自绘（SegButton/ThemeSlider/ThemeCheckBox 颜色随主题）；lucide SVG 图标替代 emoji；窗口/应用图标（蓝底圆角手柄）；slint 1.17 动态摇杆缩放（1.14 求解不稳定已修复）；默认窗口 1000×840 适配 1080p |
| 布局稳定性 | ✅ 摇杆圆固定 320px（1.14 临时方案，1.17 已改回动态 min(宽,高-24)）；震动滑块行固定 240px；统计卡 preferred-width 88px；设置面板控件自绘解决亮色白字 |
| 记录轨迹 | ✅ 左右摇杆独立 history（修复：共享队列时对方事件产生重复点被 dedup，两边同时运动时每边有效点变少）；trail 模型固定 150 长度（无效点 valid=false 不渲染），避免 for 循环增删触发布局变化导致最大化窗口被还原（slint issue #2904） |
| 摇杆自适应 | ✅ 圆形可视区 = MIN(可用宽, 可用高) 居中，窗口缩放不留空白 |
| 轨迹稀疏化 | ✅ 历史 4000 点保留，渲染按 sqrt 分布"越老越稀疏"采样 ≤150 点，长轨迹环绕一周仍可见真实画圆形状 |
| 主题切换 | ✅ 暗/亮两套色板（Theme global 10 色），设置面板即时切换 + 持久化到 [ui].theme |
| i18n | ✅ 中/英（I18n global ~40 条文案），设置面板切换 + 持久化到 [ui].language；窗口标题跟随 |
| 连接方式 | ✅ wgi 判定 = XInput 电池信息辅助（Razer 等第三方实测可靠：ALKALINE/NIMH=无线，WIRED=有线，蓝牙 DISCONNECTED 跳过）+ WGI 仅 Discharging 兜底；弃用 IsWireless（硬件能力属性） |
| 布局稳定性 | ✅ 摇杆圆 320px 固定居中（slint 1.14 绑定循环导致 min(宽,高) 求解不稳定，固定尺寸避免贴一起/溢出）；震动滑块行固定 240px（std-widgets Slider preferred 巨大会撑宽布局）；统计卡 preferred-width 88px |
| 设置持久化 | ✅ 设置面板修改即写 config.toml（帧率/日志大小/内外死区），启动时读回；帧率调整实时生效（timer interval 随 target_fps） |
| 记录日志 | ✅ 语义明确：暂停记录 = 轨迹/统计**冻结保留**（不再变化但不清空），实时摇杆/按钮照常；恢复后续记，开关切换断间隔链 |
| 震动测试 | ✅ 按钮区上方震动测试区（能力随协议显示）：WGI 4 马达（左/右/扳机滑杆）、XInput 2 马达（XInputGetCapabilities 探测）、gilrs 强/弱（EffectBuilder）、测试 1 秒/停止 |
| 连接方式 | ✅ xinput 仅真无线（2.4G）显示 4 档电量，有线/蓝牙不显示（XInput API 限制） |
| 待办 P2 | WGI 直连后端接入非标准 HID 设备（DS4/DualSense 等，SDL 映射） |
| 待办 P3 | i18n、记录日志导出、真实内存/CPU 测量 |
| 待办 P4 | 真实内存/帧率测量、release 打包 |

### 改造后代码结构

```
src/
├── main.rs               # 启动：--backend gilrs|xinput 运行时切换 → GamepadManager → UI 事件循环
├── lib.rs                # 公开 API 导出（bin 通过 crate 引用，避免重复编译 dead code）
├── core.rs               # AppConfig（含 backend 字段）+ GamepadTool（配置加载/运行时统计）
├── types.rs              # 数据模型中心：DeviceId/InputSnapshot/BackendEvent/ButtonIdx/Axis/PowerInfo
├── stats.rs              # 增量统计：PollingStats（对数直方图分位数）/DirectionBins/RadiusStats/GamepadAnalyzer + 单测
├── backend/
│   ├── mod.rs            # InputBackend trait + create_backend() 工厂（运行时切换）
│   ├── gilrs_backend.rs  # gilrs 0.11：WGI 默认 + with_default_filters(false) 保原始数据；事件映射
│   └── xinput_backend.rs # XInput：轮询→变化合成事件（阈值 0.005）；dwPacketNumber 报告率估算；虚拟手柄
├── gamepad.rs            # GamepadManager：采集线程 + Arc<RwLock<HashMap<DeviceId, DeviceEntry>>> + 热插拔 + 清空请求队列
└── ui.rs                 # 16ms Timer 只读快照；热插拔集合 diff；回调接线（切换/清空/设置）
ui/main.slint             # 仿 Tauri：手柄卡片、摇杆可视化、16 按钮、统计卡、设置面板（PopupWindow）
```

### 数据流

```
InputBackend（gilrs/xinput）
   │ BackendEvent（Connected/AxisChanged/ButtonChanged，仅变化产生，静止=无事件）
   ▼
采集线程（1ms 循环，poll_events → GamepadAnalyzer 增量统计 → 4ms 批量发布）
   │ Arc<RwLock<HashMap<DeviceId, DeviceEntry{snapshot, stats, history}>>>
   ▼
UI 线程（16ms Timer 只读快照，无锁竞争；设备集合 diff 实现热插拔）
```

### 关键实现决策

1. **运行时切换**：两个后端都编译进二进制，`--backend gilrs|xinput` 或 config.toml 的 `[gamepad] backend` 选择（命令行优先）。gilrs 只用默认 wgi feature；XInput 是自实现（不依赖 gilrs 的 xinput feature），因此无编译期冲突。
2. **事件间隔语义**：相邻事件到达时间差计入轮询率窗口（同批事件间隔=0 自动丢弃）；XInput 的静止抖动由 0.005 阈值过滤，保证"静止=无事件"。
3. **统计全 Option**：窗口样本 <2 返回 None，UI 显示 "--"，杜绝 NaN/Inf（修复 master 的 0/0 与无限累计缺陷）。
4. **min/max 窗口滚动**：极值被弹出时重扫窗口（O(window)，均摊 O(1)），修复 master 的单调漂移缺陷。
5. **方向扇区**：atan2 归一化到 [0,2π)，0°=正右；8 扇区给 UI 方向显示，32 扇区给 squareness（方形门区分度）。
6. **轨迹**：Slint 1.14 Path 不支持动态命令（issue #754），用点带（3px 圆点 + 尾部渐隐）近似轨迹。

---

## 1. 现状盘点

### 1.1 主分支 master（Tauri 2.0 + Vue 3）功能清单

**Rust 后端（src-tauri）**

| 模块 | 功能 |
|---|---|
| `cmds.rs` | `start_update(user_id, frame_rate, is_record_log)` 启动后台采集；`stop_update`；`get_gamepad_ids`（热插拔）；`set_log_size`；`clean_log` |
| `gamepad_util.rs` | `GamepadState`：XInput 封装 + 手柄集合 + 每手柄 Memo（轮询率日志、方向分类）；`record()` 250μs 高频采样 + 重复数据过滤；方向分类（8 方向、每方向最大半径） |
| `input_wrapper.rs` | `RawInput` trait 抽象（XInput/GameInput 预留）；16 按钮 + 4 轴 + 电量 |
| `math_util.rs` | 轮询间隔频率统计：去重、avg/min/max、interval |

**前端（Vue）**

- 手柄标签页（GamepadTabs）：热插拔自动切换、当前手柄断开自动切到第一个可用
- 设置面板（SettingsPanel）：帧率 30/60/120/180、日志大小 1000/2000/4000/8000、语言切换、死区滑块（inner 0~0.5、outer 0.5~2）
- 16 按键网格（GamepadButtons）：每键进度条显示模拟值、按下高亮
- SVG 摇杆（SvgJoystick）：网格背景、死区圆环、历史轨迹（线+渐变点）、当前位置连线、X/Y 数值条
- 轮询率统计（PollingRateDisplay）：Avg/Min/Max Rate、Avg Interval、Error(L/R)%
- 工具栏：显示轨迹开关、清轨迹、日志开关、清日志
- i18n（中/英/日）、启动状态与错误重试、1s 快速 + 2s 常规热插拔检测

### 1.2 当前分支 main-slint-ver（Slint 1.14.1）现状

可编译，但有 **26 个警告**（大量死代码）。已实现：4 槽位手柄卡片、简单摇杆可视化、8 按钮、性能卡片、XInput 采集、config.toml 配置。

**问题清单：**

| 类别 | 问题 |
|---|---|
| 编码 | `src/ui.rs` 与 `ui/main.slint` 有 GBK 乱码注释（"������ѭ��"），文件编码不一致 |
| 硬编码 | fps=120.0、memory=45.0/42.5 为写死值，非真实测量 |
| 架构 | 轮询（8ms Timer）+ UI 更新（16ms Timer）都在 UI 线程回调里 `try_borrow_mut` `RefCell<GamepadManager>`，存在借用冲突、UI 卡顿风险 |
| 架构 | `XInputInterface` trait + `XInputManagerWrapper` 间接层多余（同 crate 内直接调用即可） |
| 架构 | `XInputManager` 内部 `Mutex<HashMap>` 缓存与 README 宣称的"无锁架构"不符 |
| 架构 | `core.rs` 的 `GamepadTool` 与游戏手柄逻辑完全脱节（initialize 只打日志） |
| 功能 | 按钮仅 8 个，缺 DPad×4、Back/Start、L3/R3 及 LT/RT 模拟值显示 |
| 功能 | 摇杆无轨迹历史、无死区显示、无 X/Y 数值条 |
| 功能 | 无设置面板（帧率/日志大小/死区/语言）、无 i18n |
| 功能 | 无轮询率 6 项统计（只显示 avg）、drop_rate/avg_error 字段定义了但从不计算 |
| 功能 | 无热插拔（仅初始化时扫描一次）、无错误重试按钮 |
| 兼容 | 仅 XInput：Windows 专属、上限 4 个手柄、拿不到 VID/PID |
| 测试 | `benchmark.rs` 全为随机数模拟数据，非真实测量 |

---

## 2. 重构方向

### 2.1 输入层：从 XInput-only 到多后端（核心诉求“兼容更多输入”）

**gilrs 已查证能力（v0.11.2，2026-05 发布）**：

| 维度 | 结论 |
|---|---|
| 平台/协议 | Linux/BSD（evdev）、Windows（**WGI 默认** / XInput 可选）、macOS（IOKit）、Wasm（浏览器 Gamepad API）——全桌面平台兼容；Android 不支持 |
| Windows 后端切换 | Cargo features 编译期切换：`default = ["wgi"]`，启用 `xinput` 即用 XInput。**是编译期特性**，运行时切换需我们自己的 InputBackend trait 抽象（双实现，编译时选） |
| PS 系列手柄 | **WGI 后端支持**：先用 `RawGameController` 枚举任意 HID 手柄（含 DualShock 4 / DualSense / Switch Pro / Stadia），标准 Xbox 类走 `Gamepad` class，非标准设备走 SDL_GameControllerDB 映射（源码注释确认）；前提 Win10 1703+；力反馈对非 Xbox 设备不可用（微软 Q&A 确认）。XInput 后端读不到原生 PS 手柄（除非装了 DS4Windows 类驱动虚拟化为 XInput） |
| 真实数据（无死区） | XInput 返回原始 i16 轴值/0-255 扳机，无内置死区（MS 文档：死区常量供应用自己过滤）；WGI 返回原始 reading，gilrs 报的 AxisInfo.deadzone=None；⚠️ 但 gilrs **默认过滤器**（deadzone 0.1 / Jitter / axis_dpad_to_button）会裁剪数据 → 必须 `GilrsBuilder::with_default_filters(false)` |
| 事件驱动去重 | 源码确认：WGI 后端按 reading 的 timestamp 判重，`time() 相同则 skip` → 只有新数据才产生事件，“静止=无事件”天然成立 |

**因此：主方案直接用 gilrs（默认 WGI 后端），不再需要额外选型。** XInput 后端仅作为编译期选项保留（兼容旧系统/调试对比）。唯一需要你在 P2 拍板的点：
- 是否还需要 XInput 后端作为可选构建（用于对比测试或老系统兼容）→ 建议保留，成本是一个 feature

#### 事件驱动统一模型（已确认 gilrs 能力，支持“只记录运动点”思路）

gilrs 不提供 `is_moving()` 查询，但**事件驱动模型天然实现该语义**：`AxisChanged`/`ButtonChanged` 事件只在值变化时产生 → "收到轴事件 = 正在运动"。因此：

```rust
/// 统一事件模型（InputBackend::poll_events 返回）
pub enum BackendEvent {
    Connected(DeviceDescriptor),
    Disconnected(DeviceId),
    AxisChanged { device: DeviceId, axis: AxisIdx, value: f32 },
    ButtonChanged { device: DeviceId, button: ButtonIdx, pressed: bool, value: f32 },
}
```

- **gilrs 后端**：`next_event()` 直接转成 `BackendEvent`，静止时无事件 → 统计/日志天然只有运动点，无需全等去重（仅需阈值过滤微抖）
- **XInput 后端**：轮询式，由后端自己实现"变化超过阈值才发事件"，统一到同一事件模型
- **统计模块基于事件流**：`data_hz` = 事件率；`sample_hz`（原始采集率）仅 XInput 后端可通过心跳事件提供
- ⚠️ gilrs 需 `GilrsBuilder::new().with_default_filters(false).build()` 关闭内置 Jitter/deadzone 过滤器（否则轴值被裁剪 0.1 死区，统计数据失真）；事件时间用收到事件的 `Instant` 而非 `Event.time`（后者是 SystemTime，非单调）
- 运动阈值过滤：`|Δvalue| > 阈值（如 0.005）` 才算运动，替代主分支的"全等去重"（能保留真实微动，滤掉模拟量噪声）

### 2.2 核心架构：数据流与线程模型（解决 UI 卡顿与借用冲突）

当前：轮询和 UI 更新都在 UI 线程 → 重构为：

```
┌─ 采集线程（独立线程，1~4ms 间隔）───────────────────┐
│  backend.poll() → 每设备最新快照 → 共享状态          │
│  (Arc<RwLock<HashMap<DeviceId, InputSnapshot>>>)    │
│  轮询率/方向统计在采集线程内计算（数据驱动）           │
│  连接变化 → mpsc 事件通道                            │
└────────────────────────────────────────────────────┘
                    │
                    ▼ 事件通道 / 共享状态
┌─ UI 线程（Slint Timer 16ms，只读）─────────────────┐
│  读取最新快照 → 更新 Slint property                  │
│  热插拔事件 → invoke_from_event_loop 更新手柄列表    │
└────────────────────────────────────────────────────┘
```

- 采集与渲染彻底解耦，UI 线程零锁等待
- 去掉 `XInputInterface`/`XInputManagerWrapper` 间接层，`GamepadManager` 直接持有 `Box<dyn InputBackend>`
- `GamepadTool`（core.rs）职责重定义为：应用生命周期 + 配置 + 共享状态，实际管手柄

### 2.3 统计算法：不移植主分支原算法，按修正版重写

⚠️ 审查结论（详见 `docs/algorithm-review.md`）：主分支三个统计算法均有实质缺陷，**不能原样移植**：

| 算法 | 缺陷 | 修正方向 |
|---|---|---|
| `calc_frequency` 轮询率 | min/max 全局累积不重置（min_rate 单调变小永不恢复）；avg 与 min/max 窗口语义不一致；valid_count=0 时 NaN/Inf | 滑动窗口（最近 N=500 间隔）内取极值；返回 `None` 替代 NaN；增量 O(1) |
| `Direction` 方向分桶 | `precision=0` 实际按整数±0.5 弧度分桶 → 12~13 个非均匀桶，非 8 方向 | 均匀 N 扇区：`bucket = rem_euclid(floor((θ+π)/τ·N), N)` |
| `calc_avg_error` 圆误差 | 语义是"1-行程利用度"非圆误差；未覆盖方向不惩罚（只推右摇杆 error≈0）；用每方向峰值而非半径分布 | **对齐业界主流 Circularity Error**：`mean(|rᵢ−1|)`（相对理想单位圆平均绝对偏差，全量点参与），配套 quadrant error 分桶定位 + coverage 行程覆盖 + 方形门检测（详见 algorithm-review.md §3） |
| 当前分支 `gamepad.rs` | 用 SystemTime 非单调时钟（NTP 回拨会跳变）；在 UI 线程全量 O(n) 重算；`drop_rate` 从未计算（主分支也是） | 采集线程内 `Instant` 单调基准 + 增量统计；补 drop_rate（`1 - 有效点数/期望点数`） |

新统计模块设计 `src/stats.rs`：`PollingStats`（滑动窗口）+ `DirectionBins`（均匀扇区）+ `RadiusStats`（均值/方差）组合成 `GamepadAnalyzer`，按设备维护，采集线程每采样调用。

**新增指标（调研主流工具后的增量，优先级见 algorithm-review.md §7）**：间隔分位数 P50/P95/P99（轮询抖动）、静止抖动 jitter、回中偏移 drift、XInput dwPacketNumber 真实上报率。P1 落地这 4 项，其余（死区测量、方向停留、线性度）随 P2/P3 引导式 UI 实现。

建议 UI 显示两个轮询率指标避免误解：`sample_hz`（原始采集率）与 `data_hz`（事件驱动下的有效数据率，反映手柄真实上报）。

### 2.4 Slint UI 实现方案（对照主分支逐项移植）

| 主分支功能 | Slint 实现方式 | 数据绑定 |
|---|---|---|
| 手柄标签页 | `for g in gamepads:` 生成按钮 + TouchArea，选中高亮；断开自动切换逻辑放 Rust 侧 | `gamepads: [GamepadInfo]` model、`active-gamepad-id` |
| 设置面板 | `PopupWindow`（点齿轮按钮弹出），含帧率/日志大小单选组、语言下拉、死区 `Slider` | 各设置 property + callback → Rust 更新配置 |
| 16 按键网格 | `GridLayout` 4×4；按键 = Rectangle + 内嵌进度条（高度按 value 缩放）+ 按下颜色动画；LT/RT 显示模拟值 | 独立 property（如 `btn-a-pressed`）或单个 struct，**避免用 VecModel 行更新** |
| 摇杆可视化 | 自绘组件：外圆、中心线、死区圆环（`stroke-dasharray` 虚线）、当前位置点；轨迹用 `Path` 元素（polyline，16ms 增量更新）；下方 X/Y 数值条 | `left-stick: {x,y}` 结构 property；轨迹由 Rust 侧每帧下发最新段 |
| 轮询率 6 项统计 | 2×3 `GridLayout` + 复用 PerformanceCard 组件 | `performance: PerformanceData` 扩展为 6 字段 |
| 工具栏（轨迹开关/清轨迹/日志开关/清日志） | 顶部 `HorizontalLayout` + Button + callback | Rust 侧维护开关状态 + 调用清理 |
| i18n | Slint 全局字符串 property（如 `global I18n { out property <string> btn-a: ... }`），Rust 侧维护语言字符串表，切换时批量 set | 语言选择 → callback → Rust 重设全部字符串 |
| 热插拔 | 采集线程事件 → `slint::invoke_from_event_loop` 更新 model 与选中态 | 同手柄标签页 |
| 初始化/错误重试 | 现有 `is-initializing`/`has-error` 保留，补重试按钮 callback | 已有 |

**Slint 性能要点：**

- 高频数据（摇杆/按键/轨迹）用**独立 property 或 struct property** 整帧更新，不要 `set_row_data` 逐行改（当前实现正是这样，120Hz 下有隐患）
- 轨迹点如果上千，`Path` 的 data 全量更新成本高 → 只维护最近 N 段（默认 200 点足够画"轨迹"观感），或限制在 16ms 窗口内增量追加
- 动画一律用 Slint `animate` 关键字（已有先例），不在 Rust 侧开定时器
- 摇杆可加 `TouchArea` 支持鼠标拖拽模拟（debug 模式用途）

### 2.5 其他优化

- **编码修复**：全项目统一 UTF-8，重写 `ui.rs`/`main.slint` 乱码注释
- **配置**：config.toml 保留并扩展（语言、历史开关、默认死区）；设置面板改动实时写回
- **benchmark.rs 重写**：真实测量（Instant 计时真实采集+渲染路径），去掉随机数模拟；内存用真实进程内存（`windows` 的 `GetProcessMemoryInfo` 或简单 RSS 读取）
- **清理**：消灭 26 个警告；`RingBuffer::as_slice` 的 `&mut self` 改 `&self`；补单元测试（方向统计、频率计算、环形缓冲、映射）

---

## 3. 分阶段实施计划

| 阶段 | 内容 | 验收标准 |
|---|---|---|
| **P1 地基** | 修复编码乱码；清理 dead code；引入 `InputBackend` trait + 统一快照模型；采集线程与 UI 解耦；**按 `docs/algorithm-review.md` 修正版重写统计模块 `src/stats.rs`（轮询率/方向/圆误差），不移植主分支原算法** | 编译 0 警告；UI 线程不再做采集；统计模块全部单元测试通过（见 algorithm-review.md §6）；轮询率 6 项指标在后台计算并可见 |
| **P2 输入扩展** | 接入 gilrs（默认 WGI 后端：RawGameController + SDL 映射，覆盖 Xbox/PS/Switch 等各品牌；`with_default_filters(false)` 关闭内置过滤器保证原始数据；热插拔事件流）；XInput 后端作为编译期可选 feature 保留 | 各品牌手柄（含非 Xbox）可识别并统一映射；拔插手柄 UI 实时响应；**事件驱动模型下统计只含运动点**（替代全等去重）；能拿到无死区的原始轴值 |
| **P3 UI 完整移植** | 设置面板（帧率/日志/语言/死区）；16 键+进度条；摇杆轨迹+死区显示；轮询率 6 项统计卡；工具栏 | 与主分支界面功能一一对应，120fps 下 UI 无卡顿 |
| **P4 打磨** | i18n 三语言；真实 benchmark；单元测试；`--release` 打包 | 三项 benchmark 达标（120fps+/<50MB/<2s）；文档更新 |

> 依赖风险提示：P2 引入 gilrs 需要 SDL2，Windows 上有两种方案（`sdl2` bundled 编译 ~5 分钟首次构建 / 预置 SDL2.dll），需在 P2 前确认取舍。

---

## 4. 建议的工作方式

1. 从 P1 开始，逐阶段提交，每阶段可独立 review
2. P1 可以先不动 Slint UI（保留现有界面），只改数据层 —— 界面不动的前提下验证"采集线程+共享状态"通道
3. P1 完成后跑一次现有 UI，确认功能不回退，再进入 P2/P3
