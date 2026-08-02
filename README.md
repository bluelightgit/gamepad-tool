# Gamepad Tool

<p align="center">
  <img src="assets/app-icon.png" alt="Gamepad Tool" width="96">
</p>

Gamepad Tool 是一个面向 Windows 的原生游戏手柄检测与分析工具，使用 Rust 和 Slint 构建。应用直接采集手柄输入，提供摇杆、按键、轮询率、外部死区和震动能力的可视化检测。

- 平台：Windows 10/11
- 输入后端：WGI、gilrs、XInput
- 渲染方式：默认 GPU，可通过 `--renderer software` 切换软件渲染

## 界面预览

![主界面](assets/screenshot-main.png)

## 主要功能

- 实时显示左右摇杆位置、坐标和中心连线
- 记录可配置数量的最新轨迹点
- 按扇区统计摇杆外部死区范围，并区分圆内、圆上和圆外区域
- 显示按键、扳机、电量、连接方式和轮询率
- 支持震动测试、明暗主题和中英文界面

## 构建与运行

需要 Rust 工具链和 Windows 开发环境。

```bash
cargo build --release
cargo run --release
```

发布版默认不显示终端。需要查看日志时使用：

```bash
gamepad-tool.exe --verbose
```

## 许可证

本项目采用 MIT 许可证，详见 [LICENSE](LICENSE)。
