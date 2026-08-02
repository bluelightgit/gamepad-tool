//! 核心模块 - 游戏手柄工具的核心业务逻辑

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// 应用程序配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// 窗口配置
    pub window: WindowConfig,
    /// 游戏手柄配置 - 使用字符串而非具体类型避免循环依赖
    pub gamepad: GamepadConfigSerialized,
    /// 性能配置
    pub performance: PerformanceConfig,
    /// UI配置
    pub ui: UiConfig,
}

/// 窗口配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowConfig {
    pub width: u32,
    pub height: u32,
    pub min_width: u32,
    pub min_height: u32,
    pub resizable: bool,
    pub center_on_screen: bool,
}

/// 游戏手柄配置 - 序列化版本，避免循环依赖
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GamepadConfigSerialized {
    pub max_controllers: usize,
    pub poll_interval_ms: u32,
    pub enable_analog_triggers: bool,
    pub deadzone_inner: f32,
    pub deadzone_outer: f32,
    pub history_size: usize,
    /// 输入后端："gilrs"（默认）或 "xinput"（运行时切换）
    pub backend: String,
}

impl Default for GamepadConfigSerialized {
    fn default() -> Self {
        Self {
            max_controllers: 4,
            poll_interval_ms: 8,
            enable_analog_triggers: true,
            deadzone_inner: 0.05,
            deadzone_outer: 1.0,
            history_size: 2000,
            backend: "gilrs".to_string(),
        }
    }
}

/// 性能配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformanceConfig {
    pub target_fps: u32,
    pub enable_vsync: bool,
    pub history_update_throttle_ms: u32,
    pub memory_limit_mb: u32,
}

/// UI配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiConfig {
    /// 主题："dark" / "light"
    pub theme: String,
    /// 界面语言："zh" / "en"
    pub language: String,
    pub show_fps_counter: bool,
    pub show_memory_usage: bool,
    pub enable_animations: bool,
    pub button_size: u32,
    pub joystick_size: u32,
    /// 每侧摇杆显示的最近轨迹散点数量。
    #[serde(default = "default_trail_points")]
    pub trail_points: usize,
    /// 是否显示摇杆历史轨迹。
    #[serde(default = "default_display_enabled")]
    pub show_trail: bool,
    /// 是否显示外部死区扇形填充。
    #[serde(default = "default_display_enabled")]
    pub show_shape_area: bool,
}

fn default_trail_points() -> usize {
    36
}

fn default_display_enabled() -> bool {
    true
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            window: WindowConfig {
                width: 800,
                height: 600,
                min_width: 600,
                min_height: 500,
                resizable: true,
                center_on_screen: true,
            },
            gamepad: GamepadConfigSerialized {
                max_controllers: 4,
                poll_interval_ms: 8, // 约120Hz
                enable_analog_triggers: true,
                deadzone_inner: 0.05,
                deadzone_outer: 1.0,
                history_size: 2000,
                backend: "gilrs".to_string(),
            },
            performance: PerformanceConfig {
                target_fps: 120,
                enable_vsync: true,
                history_update_throttle_ms: 16,
                memory_limit_mb: 100,
            },
            ui: UiConfig {
                theme: "dark".to_string(),
                language: "zh".to_string(),
                show_fps_counter: true,
                show_memory_usage: false,
                enable_animations: true,
                button_size: 32,
                joystick_size: 120,
                trail_points: default_trail_points(),
                show_trail: default_display_enabled(),
                show_shape_area: default_display_enabled(),
            },
        }
    }
}

/// 游戏手柄工具核心类
///
/// 采用简化的架构设计，避免复杂的锁竞争：
/// - 使用固定大小的数组代替HashMap
/// - 无锁或最小锁竞争设计
/// - 面向未来API扩展的插件化架构
pub struct GamepadTool {
    /// 应用程序配置
    config: AppConfig,
    /// 运行时统计信息
    runtime_stats: RuntimeStats,
}

/// 运行时统计信息
#[derive(Debug, Clone)]
pub struct RuntimeStats {
    pub start_time: std::time::Instant,
    pub frames_rendered: u64,
    pub memory_usage_mb: f32,
    pub cpu_usage_percent: f32,
    pub last_fps_update: std::time::Instant,
    pub current_fps: f32,
}

impl Default for RuntimeStats {
    fn default() -> Self {
        Self {
            start_time: std::time::Instant::now(),
            frames_rendered: 0,
            memory_usage_mb: 0.0,
            cpu_usage_percent: 0.0,
            last_fps_update: std::time::Instant::now(),
            current_fps: 0.0,
        }
    }
}

impl GamepadTool {
    /// 创建新的游戏手柄工具实例
    pub fn new(config_path: String) -> Result<Self> {
        log::info!("正在初始化游戏手柄工具...");

        let config = Self::load_config(&config_path).context("无法加载配置文件")?;

        let runtime_stats = RuntimeStats::default();

        log::info!("游戏手柄工具初始化完成");
        Ok(Self {
            config,
            runtime_stats,
        })
    }

    /// 加载配置文件
    fn load_config(path: &str) -> Result<AppConfig> {
        let path = Path::new(path);

        if path.exists() {
            let content = std::fs::read_to_string(path).context("无法读取配置文件")?;
            let config: AppConfig = toml::from_str(&content).context("配置文件格式错误")?;
            log::info!("已加载配置文件: {}", path.display());
            Ok(config)
        } else {
            log::info!("配置文件不存在，使用默认配置");
            let config = AppConfig::default();

            // 保存默认配置
            let content = toml::to_string_pretty(&config).context("无法序列化默认配置")?;
            std::fs::write(path, content).context("无法创建默认配置文件")?;

            Ok(config)
        }
    }

    /// 初始化游戏手柄系统
    pub fn initialize(&mut self) -> Result<()> {
        log::info!("正在初始化游戏手柄系统...");
        log::info!("游戏手柄系统初始化完成");
        Ok(())
    }

    /// 获取应用程序配置
    pub fn config(&self) -> &AppConfig {
        &self.config
    }

    /// 获取运行时统计信息
    pub fn runtime_stats(&self) -> &RuntimeStats {
        &self.runtime_stats
    }

    /// 更新运行时统计信息
    pub fn update_stats(&mut self) {
        self.runtime_stats.frames_rendered += 1;

        let now = std::time::Instant::now();
        let elapsed = now.duration_since(self.runtime_stats.last_fps_update);

        if elapsed.as_secs_f32() >= 1.0 {
            self.runtime_stats.current_fps =
                self.runtime_stats.frames_rendered as f32 / elapsed.as_secs_f32();
            self.runtime_stats.last_fps_update = now;
            self.runtime_stats.frames_rendered = 0;
        }

        // TODO: 实现内存和CPU使用率检测
        self.runtime_stats.memory_usage_mb = self.estimate_memory_usage();
    }

    /// 估算内存使用量
    fn estimate_memory_usage(&self) -> f32 {
        // 简单的内存估算：仅计算配置大小
        let config_size = std::mem::size_of::<AppConfig>() as f32 / 1024.0 / 1024.0;

        config_size
    }

    /// 保存配置
    pub fn save_config(&self, path: &str) -> Result<()> {
        let content = toml::to_string_pretty(&self.config).context("无法序列化配置")?;

        std::fs::write(path, content).context("无法保存配置文件")?;

        log::info!("配置已保存到: {}", path);
        Ok(())
    }

    /// 更新配置
    pub fn update_config(&mut self, new_config: AppConfig) -> Result<()> {
        log::info!("正在更新配置...");

        // 验证新配置
        self.validate_config(&new_config)?;

        // TODO: 更新游戏手柄管理器配置
        // self.gamepad_manager.update_config(&new_config.gamepad)?;

        // 更新配置
        self.config = new_config;

        log::info!("配置更新完成");
        Ok(())
    }

    /// 验证配置
    fn validate_config(&self, config: &AppConfig) -> Result<()> {
        if config.window.width < 400 || config.window.height < 300 {
            return Err(anyhow!("窗口尺寸过小"));
        }

        if config.gamepad.max_controllers == 0 || config.gamepad.max_controllers > 8 {
            return Err(anyhow!("游戏手柄数量配置错误"));
        }

        if config.gamepad.deadzone_inner >= config.gamepad.deadzone_outer {
            return Err(anyhow!("死区配置错误"));
        }

        if config.performance.target_fps < 30 || config.performance.target_fps > 300 {
            return Err(anyhow!("目标帧率配置错误"));
        }

        Ok(())
    }

    /// 获取性能指标
    pub fn get_performance_metrics(&self) -> PerformanceMetrics {
        PerformanceMetrics {
            current_fps: self.runtime_stats.current_fps,
            memory_usage_mb: self.runtime_stats.memory_usage_mb,
            cpu_usage_percent: self.runtime_stats.cpu_usage_percent,
            frames_rendered: self.runtime_stats.frames_rendered,
            uptime_seconds: self.runtime_stats.start_time.elapsed().as_secs(),
        }
    }
}

/// 性能指标
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PerformanceMetrics {
    pub current_fps: f32,
    pub memory_usage_mb: f32,
    pub cpu_usage_percent: f32,
    pub frames_rendered: u64,
    pub uptime_seconds: u64,
}

impl Default for PerformanceMetrics {
    fn default() -> Self {
        Self {
            current_fps: 0.0,
            memory_usage_mb: 0.0,
            cpu_usage_percent: 0.0,
            frames_rendered: 0,
            uptime_seconds: 0,
        }
    }
}
