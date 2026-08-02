#![windows_subsystem = "windows"]

//! Gamepad Tool - 高性能原生游戏手柄测试工具
//!
//! 启动流程：
//! 1. 解析命令行（--backend 运行时切换 gilrs/xinput）
//! 2. 加载配置（config.toml）
//! 3. 创建输入后端 → GamepadManager → 启动采集线程
//! 4. Slint UI 事件循环（16ms 只读快照）

use clap::{Parser, ValueEnum};
use env_logger::{Builder, Env};
use log::{info, warn};
use std::error::Error;
use std::sync::{Arc, RwLock};

use gamepad_tool::backend::{create_backend, BackendKind, InputBackend};
use gamepad_tool::gamepad::GamepadManager;
use gamepad_tool::types::BackendEvent;
use gamepad_tool::ui::MainWindowController;
use gamepad_tool::GamepadTool;

/// 命令行参数
#[derive(Parser, Debug)]
#[command(name = "gamepad-tool")]
#[command(about = "高性能原生游戏手柄测试工具")]
struct Args {
    /// 启动时窗口宽度
    #[arg(short = 'w', long, default_value_t = 980)]
    width: u32,

    /// 启动时窗口高度
    #[arg(short = 't', long, default_value_t = 720)]
    height: u32,

    /// 启用详细日志
    #[arg(short = 'v', long)]
    verbose: bool,

    /// UI 渲染方式（默认 GPU；software 可降低内存但可能增加 CPU 占用）
    #[arg(long, value_enum, default_value_t = Renderer::Gpu)]
    renderer: Renderer,

    /// 启用调试模式（虚拟手柄，需 --features debug_virtual_pad）
    #[arg(short = 'd', long)]
    debug: bool,

    /// 输入后端：wgi（默认，Windows.Gaming.Input 直连）/ gilrs（SDL 映射，支持非 Xbox）/ xinput
    #[arg(short = 'b', long, default_value = "wgi")]
    backend: String,

    /// 配置文件路径
    #[arg(short = 'c', long, default_value = "config.toml")]
    config: String,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Renderer {
    Gpu,
    Software,
}

impl Renderer {
    fn slint_backend(self) -> &'static str {
        match self {
            Self::Gpu => "femtovg",
            Self::Software => "software",
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    // 解析命令行参数
    let args = Args::parse();
    std::env::set_var("SLINT_BACKEND", args.renderer.slint_backend());

    // Release 构建使用 Windows GUI 子系统，默认不会额外弹出控制台。
    // 显式传入 --verbose 时分配控制台，便于从资源管理器启动后查看日志。
    if args.verbose {
        enable_verbose_console();
    }

    // 默认关闭日志；RUST_LOG 仍可作为高级用户的环境变量覆盖项。
    let default_filter = if args.verbose { "info" } else { "off" };
    let env = Env::default().filter_or("RUST_LOG", default_filter);
    Builder::from_env(env).format_timestamp_millis().init();

    info!("启动 Gamepad Tool v{}", gamepad_tool::VERSION);
    info!("渲染后端: {}", args.renderer.slint_backend());

    if args.verbose {
        info!("命令行参数: {:?}", args);
    }

    // 加载配置
    let tool = GamepadTool::new(args.config.clone())?;
    info!(
        "配置已加载: backend={} target_fps={}",
        tool.config().gamepad.backend,
        tool.config().performance.target_fps
    );

    // 确定后端类型：命令行 > 配置文件 > 默认 wgi
    let kind = BackendKind::parse(&args.backend)
        .or_else(|| BackendKind::parse(&tool.config().gamepad.backend))
        .unwrap_or(BackendKind::Wgi);
    info!(
        "输入后端: {} ({})",
        kind.as_str(),
        match kind {
            BackendKind::Wgi => "WGI 直连",
            BackendKind::Gilrs => "gilrs (WGI + SDL)",
            BackendKind::XInput => "XInput",
        }
    );

    // 创建后端 + 管理器 + 采集线程
    let mut startup_error: Option<String> = None;
    let zh = tool.config().ui.language != "en";
    let mut manager = match create_backend(kind, args.debug) {
        Ok(backend) => GamepadManager::new(backend, args.debug).unwrap_or_else(|e| {
            let msg = if zh {
                format!("游戏手柄管理器创建失败: {e}")
            } else {
                format!("Gamepad manager creation failed: {e}")
            };
            warn!("{msg}");
            startup_error = Some(msg);
            GamepadManager::new(Box::new(UnavailableBackend), args.debug).expect("兜底管理器")
        }),
        Err(e) => {
            let msg = if zh {
                format!("后端创建失败（{}）: {e}", kind.as_str())
            } else {
                format!("Backend creation failed ({}): {e}", kind.as_str())
            };
            warn!("{msg}");
            startup_error = Some(msg);
            GamepadManager::new(Box::new(UnavailableBackend), args.debug).expect("兜底管理器")
        }
    };

    manager.set_history_size(tool.config().gamepad.history_size);
    // 轨迹开关需要在采集线程启动前同步，避免配置为关闭时先积累一段旧历史。
    manager.set_trail_recording(tool.config().ui.show_trail);

    if let Err(e) = manager.start() {
        let msg = if zh {
            format!("采集线程启动失败: {e}")
        } else {
            format!("Collector thread start failed: {e}")
        };
        warn!("{msg}");
        startup_error = Some(msg);
    } else {
        info!("采集线程已启动（后端: {}）", manager.backend_name());
    }

    let manager_shared = Arc::new(RwLock::new(manager));

    // 创建并运行主窗口
    let mut window = MainWindowController::new(
        args.width,
        args.height,
        args.config.clone(),
        tool.config().clone(),
    )?;
    window.bind_gamepad_manager(manager_shared.clone());

    if let Some(message) = startup_error {
        window.set_startup_error(message);
    } else {
        window.clear_error_state();
    }

    window.set_debug_mode(args.debug);
    window.set_verbose_logging(args.verbose);

    info!("准备启动 UI 事件循环...");
    window.run_with_tool()?;

    // 停止采集线程
    if let Ok(mut m) = manager_shared.write() {
        m.stop();
    }

    info!("应用正常退出");
    Ok(())
}

#[cfg(windows)]
fn enable_verbose_console() {
    use windows_sys::Win32::System::Console::{AllocConsole, GetConsoleWindow};

    unsafe {
        if GetConsoleWindow().is_null() {
            let _ = AllocConsole();
        }
    }
}

#[cfg(not(windows))]
fn enable_verbose_console() {}

/// 空后端（后端创建失败时兜底，UI 显示错误状态）
struct UnavailableBackend;

impl InputBackend for UnavailableBackend {
    fn name(&self) -> &'static str {
        "unavailable"
    }
    fn poll_events(&mut self, _out: &mut Vec<BackendEvent>) -> anyhow::Result<()> {
        Ok(())
    }
}
