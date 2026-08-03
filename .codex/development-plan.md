# Gamepad Tool 开发规划

## 当前实施状态（2026-08-03）

- P0 已完成代码实现：WGI 精确电量（驱动提供容量时）、XInput 原始四档、WGI 设备显示名、30 秒动态刷新。
- P0 物理设备身份解析已完成：沿 Windows PnP 父链读取总线报告名称和真实 VID/PID，WGI 名称只作降级。
- GameInput 数据源接口仍作为后续增强项；当前 Rust 生态没有成熟绑定，且最新版需要额外 Redistributable。现有 PnP 解析无需新增运行时依赖。
- 已通过格式检查、完整编译与 24 个测试。
- `GameSir-G7 Pro` 真机验证通过：WGI 注册结果为 `GameSir-G7 Pro / 3537:1004`。
- 待补充真机矩阵：蓝牙、2.4G、多台同型号和多台不同授权 XInput 手柄的关联验证。

## 目标与原则

- 输入状态、设备元数据、原始报告遥测分别建模，避免把状态变化率当作设备报告率。
- 只展示输入后端或设备驱动真实提供的数据；缺失值显示“未知”，不生成伪百分比或伪型号。
- 所有统计按物理/逻辑设备独立记录，多手柄数据不得合并。
- 高频采集与 UI 刷新解耦，UI 只消费低频聚合快照。

## P0：电量与设备名称

### 电量数据模型

- `PowerInfo` 同时保留：
  - 精确百分比 `percent: Option<u8>`；
  - 原始档位 `PowerLevel`；
  - 充电状态；
  - 当前连接是否为无线。
- WGI：
  - 调用 `RawGameController::TryGetBatteryReport()`；
  - 优先按 `RemainingCapacity / FullChargeCapacity` 计算百分比；
  - 满充容量或剩余容量缺失时显示“未知”，不使用设计容量推算当前百分比；
  - 每 30 秒刷新一次，连接时立即读取。
- XInput：
  - 保留 `EMPTY / LOW / MEDIUM / FULL` 四档原始语义；
  - UI 显示“空 / 低 / 中 / 满”，不转换为百分比文本；
  - 每 30 秒刷新一次，连接时立即读取。
- gilrs：保留其 `Discharging(u8)` / `Charging(u8)` 已提供的百分比。
- 有线或未知电池不显示电量条。

### 设备名称

- 新增独立的物理设备元数据层，不直接把 WGI/XInput 兼容层名称当作真实型号。
- 首选 GameInput `GameInputDeviceInfo` 获取 `displayName`、真实 VID/PID、PnP Path、Container ID、硬件及固件版本；输入状态仍可继续由 WGI 读取。
- 根据 GameInput 的 PnP Path 定位设备节点，并沿父设备向上查询 `DEVPKEY_Device_BusReportedDeviceDesc`；优先采用物理根设备由 USB/蓝牙总线上报的品牌型号。
- 同时保留“物理设备身份”和“兼容接口身份”。例如授权 XInput 手柄的接口可能是 `VID_045E/PID_02FF`，物理根设备仍有厂商自己的 VID/PID。
- 名称降级顺序：物理设备 `BusReportedDeviceDesc` → GameInput `displayName` → 本地 VID/PID 型号库 → WGI `DisplayName` → 通用后端名称。
- WGI `NonRoamableId` 只用于 WGI 内部稳定识别；它是应用本地 ID，不能直接当作 PnP Path。
- 多手柄同时连接时必须通过 PnP Path/Container ID 精确关联，不使用“枚举顺序”或单纯 VID/PID 猜测。
- 当前真机证据：WGI/XInput 子设备报告 `VID_045E/PID_02FF`，其物理父设备为 `VID_3537/PID_1004`，`BusReportedDeviceDesc` 为 `GameSir-G7 Pro`。

### UI 验收

- WGI 有容量数据：显示例如 `73%`，进度条按 73% 填充。
- WGI 无容量数据：不显示伪百分比。
- XInput 无线设备：显示“空 / 低 / 中 / 满”之一。
- 有线设备：不显示电量。
- 电量刷新后无需重新插拔设备即可更新手柄卡片。
- WGI 卡片显示硬件提供的设备名称。

## P1：高轮询率与报告遥测

- 新增 Raw Input 遥测层，WGI/XInput 继续负责标准按键映射和震动。
- 使用 `WM_INPUT`、`GetRawInputBuffer` 和 `RAWHID.dwCount` 按设备记录原始报告数。
- 使用单调高精度时钟记录：
  - 原始报告率；
  - 有效状态变化率；
  - P50/P95/P99 间隔；
  - 最大停顿、批处理比例和重复报告比例。
- 将当前“轮询率”拆分为：原始报告率、有效变化率、采集循环率。
- 修正当前多设备报告率合并以及丢帧率统计口径。
- 1000 Hz 以下以毫秒显示间隔，1000 Hz 及以上切换为微秒。

## P2：引导式手柄测试流程

- 摇杆静止：中心偏移、抖动、漂移方向。
- 摇杆慢推：内死区、启动阈值、线性度、迟滞和有效分辨率。
- 摇杆圆周：圆度、覆盖率、方形门和方向不对称。
- 摇杆回中：回中时间、过冲、反弹和 snapback。
- 扳机：起止死区、曲线、步数、迟滞和左右差异。
- 按键/D-pad：逐键映射、漏键、重复触发、按键抖动和组合键。
- 无线专项：USB/蓝牙/2.4G 对比、休眠唤醒、重连和电量刷新。
- 长时间稳定性：报告率漂移、断流、队列积压和异常重连。
- 震动：左右马达及扳机马达隔离、渐变和停止保护。

## P3：设备详情与高级能力

- 在 P0 元数据接入稳定后，再评估 GameInput 是否替代 WGI 成为统一输入读取后端。
- 展示硬件版本、固件版本、Container ID、PnP Path 和能力清单。
- 对支持的设备增加陀螺仪、加速度计、触摸板和高级触觉测试。
- 处理 Steam Input、DS4Windows 等虚拟设备与物理设备的关联和去重。

## P4：报告与对比

- 导出 JSON/CSV 测试会话。
- 保存设备名称、VID/PID、固件、后端、连接方式、测试参数和统计结果。
- 支持同一手柄不同连接方式、固件版本和测试时间之间的 A/B 对比。
- 端到端物理输入延迟仅在连接外部测量硬件时提供，应用内部时间不标记为控制器总延迟。
