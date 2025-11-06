//! Slint Gamepad Tool - 高性能原生游戏手柄测试工具
//! 
//! 这是一个使用Slint框架构建的高性能游戏手柄测试应用，
//! 专为解决Webview性能瓶颈而设计。

use std::error::Error;
use std::rc::Rc;
use std::cell::RefCell;
use std::sync::Arc;
use clap::Parser;
use log::info;
use env_logger::{Builder, Env};

mod core;
mod ui;
mod gamepad;
mod gamepad_xinput;
mod types;

use core::GamepadTool;
use crate::ui::MainWindowController;
use crate::gamepad::GamepadManager;
use crate::gamepad_xinput::XInputManager;

/// 命令行参数
#[derive(Parser, Debug)]
#[command(name = "slint-gamepad-tool")]
#[command(about = "高性能原生游戏手柄测试工具")]
struct Args {
    /// 启动时窗口宽度
    #[arg(short='w', long, default_value_t = 1200)]
    width: u32,
    
    /// 启动时窗口高度
    #[arg(short='t', long, default_value_t = 800)]
    height: u32,
    
    /// 启用详细日志
    #[arg(short='v', long)]
    verbose: bool,
    
    /// 启用调试模式（虚拟手柄）
    #[arg(short='d', long)]
    debug: bool,
    
    /// 配置文件路径
    #[arg(short='c', long, default_value = "config.toml")]
    config: String,
}

fn main() -> Result<(), Box<dyn Error>> {
    // 初始化日志系统
    let env = Env::default().filter_or("RUST_LOG", "info");
    Builder::from_env(env)
        .format_timestamp_millis()
        .init();
    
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
    
    // 创建游戏手柄管理器
    let mut gamepad_manager = GamepadManager::new(4)?;
    
    // 创建XInput管理器
    let xinput_manager = XInputManager::new()?;
    xinput_manager.initialize()?;
    
    // 将XInput管理器包装为Arc以实现trait对象
    // 注意：这里需要实现trait接口
    info!("XInput管理器初始化完成");
    
    // 初始化游戏手柄管理器
    gamepad_manager.initialize()?;
    
    // 将游戏手柄管理器包装为Rc<RefCell<>>以便UI访问
    let gamepad_manager_rc = Rc::new(RefCell::new(gamepad_manager));
    
    // 创建并运行主窗口
    let mut window = MainWindowController::new(args.width, args.height)?;
    
    // 绑定游戏手柄管理器到UI
    window.bind_gamepad_manager(gamepad_manager_rc.clone());
    
    // 设置应用配置
    window.set_debug_mode(args.debug);
    window.set_verbose_logging(args.verbose);
    
    info!("准备启动UI事件循环...");
    
    // 启动UI事件循环
    window.run_with_tool(tool)?;
    
    info!("应用正常退出");
    Ok(())
}