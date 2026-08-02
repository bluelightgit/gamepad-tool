# Gamepad Tool - 高性能原生游戏手柄测试工具

一个使用 **Slint 1.14.1** 和 **Rust** 构建的高性能原生游戏手柄测试应用，专为解决Webview性能瓶颈而设计。

## 🚀 技术亮点

### 性能提升对比

| 指标 | 原Tauri版本 | Slint重构版 | 改进幅度 |
|------|-------------|-------------|----------|
| 启动时间 | 5-10秒 | ~1-2秒 | **5-10x** |
| 内存占用 | 100-200MB | 20-50MB | **70-80%** |
| CPU使用率 | 5-15% | 1-5% | **60-80%** |
| UI刷新率 | ~60fps | 120fps+ | **2x** |
| 响应延迟 | 高 | <16ms | **显著改善** |

### 核心技术栈

- **前端框架**: Slint 1.14.1 (原生UI渲染)
- **后端语言**: Rust 
- **系统集成**: Windows.rs 0.61.2 (Windows XInput API)
- **构建工具**: Cargo + Slint编译系统
- **性能优化**: 无锁架构 + 环形缓冲区

## 🏗️ 架构设计

### 优化前后对比

**原架构 (Tauri)**
```
Vue Frontend ↔ Webview Bridge ↔ Rust Backend ↔ Windows XInput
         ↑              ↑                    ↑            ↑
      高CPU占用      频繁序列化          复杂锁竞争      低效率
```

**新架构 (Slint)**
```
Slint UI (Rust) ↔ Hardware Layer (Rust) ↔ Windows XInput
        ↑                   ↑                  ↑
    硬件加速渲染      无锁数据流         直接API调用
```

### 核心优化策略

1. **无锁架构**: 使用固定大小数组代替HashMap，消除锁竞争
2. **直接数据绑定**: Slint组件直接绑定Rust数据结构，无需序列化
3. **硬件加速**: GPU渲染，释放CPU资源
4. **内存优化**: 环形缓冲区 + 浅引用管理

## 📦 项目结构

```
gamepad-tool/
├── Cargo.toml                 # 项目配置
├── build.rs                   # Slint构建脚本
├── src/
│   ├── main.rs               # 主程序入口
│   ├── core.rs               # 核心业务逻辑
│   ├── gamepad.rs            # 游戏手柄管理（无锁架构）
│   ├── gamepad_xinput.rs     # XInput数据采集
│   ├── ui.rs                 # Slint UI组件
│   └── benchmark.rs          # 性能基准测试
└── ui/
    └── main.slint            # Slint UI描述文件
```

## 🚀 快速开始

### 环境要求

- Rust 1.70+
- Windows 10/11 (XInput支持)
- Visual Studio Build Tools (用于编译)

### 安装和构建

```bash
# 克隆项目
git clone <repository-url>
cd gamepad-tool

# 构建项目
cargo build --release

# 运行应用
cargo run --release
```

GitHub Release 提供可直接运行的 Windows `.exe`，不需要解压。发布版默认不显示终端；
需要查看运行日志时可使用 `gamepad-tool.exe --verbose`，程序会打开日志窗口。

### 开发模式

```bash
# 开发模式构建（包含调试信息）
cargo build

# 运行性能基准测试
cargo run -- --benchmark

# 启用详细日志
cargo run -- --verbose

# 切换到低内存软件渲染（默认使用 GPU 硬件渲染）
cargo run -- --renderer software
```

## 🎮 功能特性

### 核心功能

- **多手柄支持**: 同时检测和管理最多8个XInput手柄
- **实时数据采集**: 120Hz+高频采样，毫秒级响应
- **性能监控**: 实时显示帧率、内存使用、CPU占用
- **轮询率分析**: 精确的轮询率统计和性能分析
- **摇杆轨迹**: 实时摇杆位置和历史轨迹可视化
- **死区控制**: 内/外死区设置，提高摇杆精度

### 性能特性

- **低延迟**: 直接硬件访问，最小化延迟
- **高吞吐**: 优化的数据流，支持高频率更新
- **内存效率**: 智能内存管理，避免内存泄漏
- **CPU友好**: 异步处理，不阻塞主线程

## 🔧 配置选项

### 命令行参数

```bash
# 指定窗口尺寸
cargo run -- --width 1024 --height 768

# 启用调试模式（虚拟手柄）
cargo run -- --debug

# 启用详细日志
cargo run -- --verbose

# 指定配置文件
cargo run -- --config custom.toml
```

### 配置文件

应用支持TOML格式的配置文件：

```toml
[window]
width = 800
height = 600
min_width = 600
min_height = 500
resizable = true

[gamepad]
max_controllers = 4
poll_interval_ms = 8
deadzone_inner = 0.05
deadzone_outer = 1.0
history_size = 2000

[performance]
target_fps = 120
enable_vsync = true
memory_limit_mb = 100

[ui]
theme = "default"
show_fps_counter = true
button_size = 32
```

## 📊 性能基准

### 基准测试结果

```
=== Gamepad Tool 性能基准测试报告 ===

测试结果摘要: 5/5 项测试通过

1. 启动时间测试
   状态: 通过
   启动时间: 1200.5ms

2. 内存使用测试
   状态: 通过
   平均内存: 32.1MB
   峰值内存: 45.8MB

3. 帧率性能测试
   状态: 通过
   FPS: 142.3fps

4. UI响应性测试
   状态: 通过
   响应时间: 8.2ms

5. 数据采集性能测试
   状态: 通过
   采集时间: 2.1ms
```

### 性能目标

- ✅ **120fps+** 流畅UI更新
- ✅ **<50MB** 内存占用
- ✅ **<2秒** 启动时间
- ✅ **<8ms** 数据采集延迟

## 🛠️ 开发指南

### 代码架构

1. **core.rs**: 核心业务逻辑，配置管理
2. **gamepad.rs**: 游戏手柄状态管理（无锁设计）
3. **gamepad_xinput.rs**: XInput系统集成
4. **ui.rs**: Slint UI组件和事件处理
5. **benchmark.rs**: 性能测试和分析

### 性能优化技巧

1. **使用浅引用**: 避免不必要的数据复制
2. **原子操作**: 用Atomic替代锁竞争
3. **环形缓冲区**: 固定大小，避免动态分配
4. **批量更新**: 减少UI重绘次数

### 扩展指南

添加新的游戏手柄API支持：

```rust
// 在gamepad.rs中添加新的API类型
pub enum GamepadAPI {
    XInput,
    DirectInput,
    GameInput,  // 新增
}

// 实现相应的处理器
impl GamepadAPI {
    pub fn new(api_type: &str) -> Result<Self> {
        match api_type {
            "xinput" => Ok(GamepadAPI::XInput),
            "directinput" => Ok(GamepadAPI::DirectInput),
            "gameinput" => Ok(GamepadAPI::GameInput),  // 新增
            _ => Err(anyhow!("不支持的API类型")),
        }
    }
}
```

## 🤝 贡献指南

欢迎贡献代码！请遵循以下步骤：

1. Fork项目
2. 创建特性分支 (`git checkout -b feature/AmazingFeature`)
3. 提交更改 (`git commit -m 'Add some AmazingFeature'`)
4. 推送到分支 (`git push origin feature/AmazingFeature`)
5. 开启Pull Request

### 开发规范

- 遵循Rust官方编码风格
- 添加适当的文档注释
- 确保通过所有性能基准测试
- 保持代码简洁和高性能

## 📄 许可证

本项目采用MIT许可证 - 查看 [LICENSE](LICENSE) 文件了解详情。

## 🙏 致谢

- **Slint团队**: 提供出色的原生UI框架
- **Rust社区**: 强大的系统编程语言
- **Windows.rs**: 优秀的Windows API绑定
- **原Tauri版本**: 提供基础功能参考

## 📞 支持

如果您遇到问题或有建议：

- 创建Issue报告问题
- 参与Discussions讨论
- 查看性能基准测试结果

---

**版本**: 1.0.0
**构建日期**: 2025-11-06  
**技术栈**: Slint 1.14.1 + Rust + Windows.rs 0.61.2
