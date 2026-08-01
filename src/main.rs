//! Slint Gamepad Tool - 高性能原生游戏手柄测试工具
//!
//! 启动流程：
//! 1. 解析命令行（--backend 运行时切换 gilrs/xinput）
//! 2. 加载配置（config.toml）
//! 3. 创建输入后端 → GamepadManager → 启动采集线程
//! 4. Slint UI 事件循环（16ms 只读快照）

use clap::Parser;
use env_logger::{Builder, Env};
use log::{info, warn};
use std::error::Error;
use std::sync::{Arc, RwLock};

/// 设置进程 DPI 感知：否则 Windows 会对窗口尺寸做 DPI 虚拟化缩放
/// （实测 slint 报告 1000×950 但实际窗口仅 482×988），UI 内容也会变小。
fn enable_dpi_awareness() {
    #[cfg(windows)]
    unsafe {
        // 进程级 DPI 感知（SetProcessDPIAware 即可满足需求）：
        // 让物理像素坐标直接生效，避免窗口尺寸被系统虚拟化缩放
        let _ = windows::Win32::UI::WindowsAndMessaging::SetProcessDPIAware();
    }
}

use slint_gamepad_tool::backend::{create_backend, BackendKind, InputBackend};
use slint_gamepad_tool::gamepad::GamepadManager;
use slint_gamepad_tool::types::BackendEvent;
use slint_gamepad_tool::ui::MainWindowController;
use slint_gamepad_tool::GamepadTool;

/// 命令行参数
#[derive(Parser, Debug)]
#[command(name = "slint-gamepad-tool")]
#[command(about = "高性能原生游戏手柄测试工具")]
struct Args {
    /// 启动时窗口宽度
    #[arg(short = 'w', long, default_value_t = 1000)]
    width: u32,

    /// 启动时窗口高度
    #[arg(short = 't', long, default_value_t = 840)]
    height: u32,

    /// 启用详细日志
    #[arg(short = 'v', long)]
    verbose: bool,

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

fn main() -> Result<(), Box<dyn Error>> {
    enable_dpi_awareness();

    // 初始化日志系统
    let env = Env::default().filter_or("RUST_LOG", "info");
    Builder::from_env(env).format_timestamp_millis().init();

    info!("启动 Slint Gamepad Tool v{}", slint_gamepad_tool::VERSION);

    // 解析命令行参数
    let args = Args::parse();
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
