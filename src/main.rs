//! Slint Gamepad Tool - 高性能原生游戏手柄测试工具
//!
//! 这是一个使用Slint框架构建的高性能游戏手柄测试应用，
//! 专为解决Webview性能瓶颈而设计。

use clap::Parser;
use env_logger::{Builder, Env};
use log::{info, warn};
use std::cell::RefCell;
use std::error::Error;
use std::rc::Rc;
use std::sync::Arc;

mod core;
mod gamepad;
mod gamepad_xinput;
mod types;
mod ui;

use crate::gamepad::GamepadManager;
use crate::gamepad_xinput::XInputManager;
use crate::ui::MainWindowController;
use core::GamepadTool;

/// 命令行参数
#[derive(Parser, Debug)]
#[command(name = "slint-gamepad-tool")]
#[command(about = "高性能原生游戏手柄测试工具")]
struct Args {
    /// 启动时窗口宽度
    #[arg(short = 'w', long, default_value_t = 1200)]
    width: u32,

    /// 启动时窗口高度
    #[arg(short = 't', long, default_value_t = 800)]
    height: u32,

    /// 启用详细日志
    #[arg(short = 'v', long)]
    verbose: bool,

    /// 启用调试模式（虚拟手柄）
    #[arg(short = 'd', long)]
    debug: bool,

    /// 配置文件路径
    #[arg(short = 'c', long, default_value = "config.toml")]
    config: String,
}

fn main() -> Result<(), Box<dyn Error>> {
    // 初始化日志系统
    let env = Env::default().filter_or("RUST_LOG", "info");
    Builder::from_env(env).format_timestamp_millis().init();

    info!("启动 Slint Gamepad Tool v1.0.0");

    // 解析命令行参数
    let args = Args::parse();

    if args.verbose {
        info!("命令行参数: {:?}", args);
    }

    // 创建游戏手柄工具实例
    let mut tool = GamepadTool::new(args.config)?;

    // 初始化游戏手柄系统
    tool.initialize()?;

    info!("游戏手柄系统初始化完成");

    // Prepare the native gamepad manager and wire it up to XInput
    let mut gamepad_manager = GamepadManager::new(4)?;
    let mut startup_error: Option<String> = None;

    match XInputManager::new() {
        Ok(manager) => {
            let manager = Arc::new(manager);
            match gamepad_manager.bind_xinput(manager.clone()) {
                Ok(()) => {
                    if let Err(err) = gamepad_manager.initialize() {
                        warn!("Failed to initialize gamepad manager: {err:?}");
                        startup_error =
                            Some(format!("Unable to initialize gamepad manager: {err}"));
                    } else {
                        info!("XInput manager initialized");
                        info!("Gamepad manager is ready");
                    }
                }
                Err(err) => {
                    warn!("XInput initialization failed: {err:?}");
                    startup_error = Some(format!("XInput initialization failed: {err}"));
                }
            }
        }
        Err(err) => {
            warn!("Unable to create XInput manager: {err:?}");
            startup_error = Some(format!("Unable to create XInput manager: {err}"));
        }
    }

    let gamepad_manager_rc = Rc::new(RefCell::new(gamepad_manager));

    // 创建并运行主窗口
    let mut window = MainWindowController::new(args.width, args.height)?;

    // 绑定游戏手柄管理器到UI
    window.bind_gamepad_manager(gamepad_manager_rc.clone());
    if let Some(message) = startup_error {
        window.set_startup_error(message);
    } else {
        window.clear_error_state();
    }

    // 设置应用配置
    window.set_debug_mode(args.debug);
    window.set_verbose_logging(args.verbose);

    info!("准备启动UI事件循环...");

    // 启动UI事件循环
    window.run_with_tool(tool)?;

    info!("应用正常退出");
    Ok(())
}
