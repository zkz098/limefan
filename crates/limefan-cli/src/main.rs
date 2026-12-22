// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 命令行工具。
//!
//! 五组能力：
//!
//! * `profile` —— 管理 TOML 配置档（多套配置、"当前用哪套"）；
//! * `validate` / `show` —— 校验与规范化配置，**不需要任何硬件**；
//! * `sim` —— 用模拟硬件或真实硬件跑控制环，逐 tick 看曲线与指令；
//! * `hardware` —— 直接与 LHM sidecar 对话：枚举传感器、读数、写占空比、诊断；
//! * `status` —— 引擎在不在跑、后端是谁、跑了多久。
//!
//! # 引擎在跑的时候，这个 CLI 是**客户端**
//!
//! 控制环可以常驻在 `limefan-service` 里。这时 CLI 不该再自己起一个引擎
//! （两个引擎会互相把对方的写入判成"外部篡改"，风扇会在两个值之间跳）：
//!
//! * `status` / `sim --apply` / `calibrate` / `hardware set|restore` 会**通过引擎**执行；
//! * 连不上引擎时才自己起一个临时的，并在退出时关掉；
//! * `--direct` 可以强制直连硬件（诊断用）。
//!
//! 这个判断只看一件事：`\\.\pipe\limefan-ctl` 连得上吗。
//!
//! ```text
//! limefan profile init                       # 写入示例配置并设为当前
//! limefan validate                           # 校验当前配置
//! limefan sim --ticks 20                     # 用模拟硬件跑（默认，安全）
//! limefan sim --backend lhm                  # 接真实硬件但**空跑**（不写寄存器）
//! limefan sim --backend lhm --apply          # 真的开始控
//! limefan hardware list                      # 看真实硬件上有什么
//! limefan hardware doctor                    # 我的配置在这台机器上能用吗？
//! limefan hardware set /lpc/nct6687d/control/0 60 --yes
//! limefan status                              # 引擎在跑吗？
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand, ValueEnum};
use limefan_backend_lhm::{
    LhmHardware, SidecarProcess, connect_existing, discover_executable, missing_executable_hint,
};
use limefan_config::{LimefanConfig, ProfileStore};
use limefan_core::{CalibrationOutcome, ScannerOptions, SensorId, Severity};
use limefan_ctl::{CTL_PIPE, CtlClient, EngineLock, LockError, StatusPayload};
use limefan_engine::{DryRunHardware, Engine, Hardware, MockHardware, demo_config, hardware::inventory_of};
use limefan_ipc::{DEFAULT_LHM_PIPE, PipeName};

mod adopt_cmd;
mod calibrate_cmd;
mod hardware_cmd;
mod ops_cmd;
mod service_cmd;
mod sim_cmd;

pub(crate) use adopt_cmd::*;
pub(crate) use calibrate_cmd::*;
pub(crate) use hardware_cmd::*;
pub(crate) use ops_cmd::*;
pub(crate) use service_cmd::*;
pub(crate) use sim_cmd::*;

#[derive(Debug, Parser)]
#[command(
    name = "limefan",
    version,
    about = "风扇控制（开发版 CLI）",
    long_about = "配置档管理 + 配置校验 + 控制逻辑模拟 + 硬件直连诊断。"
)]
struct Cli {
    /// 覆盖配置目录（默认按平台约定；便携版可用它把配置放在程序旁边）。
    #[arg(long, global = true, value_name = "DIR")]
    config_dir: Option<PathBuf>,

    /// LHM sidecar 的管道名。
    #[arg(long, global = true, value_name = "NAME", default_value = DEFAULT_LHM_PIPE)]
    sidecar_pipe: String,

    /// 单次管道往返的超时（毫秒）。
    #[arg(long, global = true, value_name = "MS", default_value_t = 2000)]
    sidecar_timeout_ms: u64,

    /// 需要时自动拉起 sidecar（可执行文件放在本程序旁边，或用 LIMEFAN_LHM_SIDECAR 指定）。
    #[arg(long, global = true)]
    spawn_sidecar: bool,

    /// 控制面管道名（引擎宿主监听它）。
    #[arg(long, global = true, value_name = "NAME", default_value = CTL_PIPE)]
    ctl_pipe: String,

    /// 不用已经在运行的引擎，一律直连硬件。
    ///
    /// 诊断用：正常情况下，引擎在跑时命令会通过引擎执行（否则两个写入者会互相打架）。
    #[arg(long, global = true)]
    direct: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// 管理配置档（TOML）。
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
    /// 校验配置，逐条列出问题。
    Validate(ConfigSource),
    /// 打印规范化后的配置（补全默认值之后的形式）。
    Show(ConfigSource),
    /// 跑控制环，逐 tick 打印曲线与指令。
    Sim {
        #[command(flatten)]
        source: ConfigSource,
        /// 用哪个硬件后端：`fake` 是内置模拟硬件，`lhm` 接真实硬件。
        #[arg(long, default_value = "fake")]
        backend: Backend,
        /// `--backend lhm` 时真的写寄存器。**不加这个参数就只是空跑。**
        #[arg(long)]
        apply: bool,
        /// 运行多少个 tick（1 tick = 1 秒）。
        #[arg(long, short, default_value_t = 15)]
        ticks: u64,
        /// 温度脚本文件；每行一个 tick（只对 `--backend fake` 有效）。
        #[arg(long, short)]
        script: Option<PathBuf>,
        /// 脚本用完后是否循环。
        #[arg(long)]
        loops: bool,
        /// 输出格式。
        #[arg(long, default_value = "table")]
        format: OutputFormat,
    },
    /// 用一个示例配置看看后端能提供什么（模拟硬件）。
    ListSensors(ConfigSource),
    /// 直接与 LHM sidecar 对话。
    Hardware {
        #[command(subcommand)]
        command: HardwareCommand,
    },
    /// 管理开机自启（计划任务）。
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// 引擎在跑吗？后端是谁？跑了多久？
    Status {
        #[command(flatten)]
        source: ConfigSource,
    },
    /// 自动校准：扫出风扇的 %↔RPM 对应关系与启动/停止点。
    ///
    /// 这会**真的把风扇转起来**（含满速），所以默认要加 --yes 才动手。
    Calibrate {
        /// 要校准的控制点 id；省略时用 `--all`。
        id: Option<String>,
        /// 校准配置里全部启用了的控制点（逐个进行）。
        #[arg(long)]
        all: bool,
        /// 确认真的开始校准。
        #[arg(long, short = 'y')]
        yes: bool,
        /// 更快的扫描（稳定性判定更松、每级等得更短）。
        #[arg(long)]
        fast: bool,
        /// 把结果写回配置档。
        #[arg(long)]
        save: bool,
        /// 写回哪个配置档；省略则用当前配置档。
        #[arg(long, short = 'p', value_name = "NAME")]
        profile: Option<String>,
        /// 用哪个硬件后端。
        #[arg(long, default_value = "lhm")]
        backend: Backend,
        /// 每级之间的间隔（毫秒）。默认 1000（与引擎的 tick 一致）。
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
        /// 只在阶段切换时打印进度。
        #[arg(long)]
        quiet: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ServiceMode {
    /// 按当前操作系统自动选择（Windows 默认计划任务，Linux 默认 systemd）。
    Auto,
    /// Windows 计划任务（登录时最高权限启动）。
    Task,
    /// 真正的 Windows 服务（SCM / LocalSystem，无人登录即可运行）。
    WinService,
    /// Linux systemd 系统服务（含 Type=notify 与可选 udev 规则）。
    Systemd,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ServiceCommand {
    /// 安装开机自启（Windows 计划任务 / Windows 服务 / Linux systemd）。
    Install {
        /// 安装模式：auto / task / win-service / systemd。
        #[arg(long, value_enum, default_value_t = ServiceMode::Auto)]
        mode: ServiceMode,
        /// 服务可执行文件；省略则找与本程序同目录的 `limefan-service`。
        #[arg(long, value_name = "FILE")]
        executable: Option<PathBuf>,
        /// 计划任务登录后延迟多少秒再启动。
        #[arg(long, default_value_t = 30)]
        delay_seconds: u64,
        /// 显式指定后端（例如 `auto` / `pawnio` / `lhm` / `hwmon`）。
        #[arg(long)]
        backend: Option<String>,
        /// 显式指定服务配置目录（Linux systemd 默认 `/etc/limefan`）。
        #[arg(long, value_name = "DIR")]
        config_dir: Option<PathBuf>,
        /// Linux systemd 模式下额外写入 `99-limefan-hwmon.rules` 授予指定用户组 PWM 写权限。
        #[arg(long, value_name = "GROUP")]
        udev_group: Option<String>,
        /// 安装完成后立即启动服务。
        #[arg(long)]
        start: bool,
        /// 只打印将要做什么，不改系统。
        #[arg(long)]
        dry_run: bool,
    },
    /// 卸载开机自启 / 系统服务。
    Uninstall {
        #[arg(long, value_enum, default_value_t = ServiceMode::Auto)]
        mode: ServiceMode,
        #[arg(long)]
        dry_run: bool,
    },
    /// 启动系统服务（win-service / systemd）。
    Start {
        #[arg(long, value_enum, default_value_t = ServiceMode::Auto)]
        mode: ServiceMode,
    },
    /// 停止系统服务（win-service / systemd）。
    Stop {
        #[arg(long, value_enum, default_value_t = ServiceMode::Auto)]
        mode: ServiceMode,
    },
    /// 查看服务安装与运行状态。
    Status {
        #[arg(long, value_enum, default_value_t = ServiceMode::Auto)]
        mode: ServiceMode,
    },
}

#[derive(Debug, Subcommand)]
pub(crate) enum ProfileCommand {
    /// 创建示例配置档（默认名 `default`）并设为当前。
    Init {
        /// 配置档名字。
        #[arg(long, short = 'n', default_value = limefan_config::DEFAULT_PROFILE)]
        name: String,
        /// 已存在时覆盖它。
        #[arg(long)]
        force: bool,
    },
    /// 列出全部配置档。
    List,
    /// 切换当前配置档。
    Use { name: String },
    /// 重命名配置档。
    Rename { from: String, to: String },
    /// 删除配置档。
    Delete {
        name: String,
        /// 不询问确认。
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// 打印规范化后的完整 TOML。
    Show {
        /// 配置档名字；省略则用当前配置档。
        name: Option<String>,
    },
    /// 从 FanControl 的 `userConfig.json` 导入配置档。
    ImportFancontrol {
        /// FanControl 配置文件路径（通常为 `userConfig.json`）。
        path: PathBuf,
        /// 导入后保存的配置档名字。
        #[arg(long, short = 'n', default_value = "fancontrol")]
        name: String,
        /// 导入后立即设为当前配置档。
        #[arg(long)]
        activate: bool,
        /// 已存在同名配置档时允许覆盖。
        #[arg(long)]
        force: bool,
    },
    /// 打印配置目录。
    Path,
}

#[derive(Debug, Subcommand)]
pub(crate) enum HardwareCommand {
    /// 枚举 sidecar 看到的传感器与控制点。
    List,
    /// 打印一次快照。
    Snapshot,
    /// 每秒打印一次快照。
    Watch {
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
        /// 打印多少次就退出；省略则一直跑。
        #[arg(long, short)]
        count: Option<u64>,
    },
    /// 给一个控制点写占空比。
    Set {
        /// 控制点 id（从 `hardware list` 复制）。
        id: String,
        /// 占空比（0..=100）。
        percent: f32,
        /// 即使值与硬件缓存相同也强制写一次。
        #[arg(long)]
        force: bool,
        /// 确认真的要写。不加这个参数只会打印"将要做什么"。
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// 把一个控制点交还固件（BIOS 曲线 / 显卡 zero-RPM）。
    Restore {
        id: String,
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// 拉取 sidecar 的完整硬件报告。
    Report,
    /// 按本机真实硬件生成一份配置模板（并设为当前配置档）。
    ///
    /// 省掉手工抄 id：温度源按"CPU 优先、主板次之"自动挑，控制点全部绑到
    /// `Case`（CPU 与主板的较大者）。生成后请按实际接线调整。
    Adopt {
        /// 配置档名字。
        #[arg(long, short = 'n', default_value = limefan_config::DEFAULT_PROFILE)]
        name: String,
        /// 已存在时覆盖它。
        #[arg(long)]
        force: bool,
        /// 只打印将要生成的配置，不写文件。
        #[arg(long)]
        dry_run: bool,
        /// 也把显卡风扇的控制点启用（默认不启用，见 `adopt_config` 的注释）。
        #[arg(long)]
        include_gpu: bool,
    },
    /// 打印 `--backend auto` 会选哪个后端、以及为什么。
    Backend,
    /// 把两个后端的读数**逐条对比**（B1 的验收工具）。
    ///
    /// 同时打开 LHM sidecar 与纯 Rust 后端，各采一次，按传感器 id 配对比较。
    /// 两边都是只读的，所以可以同时开着；ISA 总线互斥体保证它们不会互相踩。
    Compare {
        /// 允许的最大温度差（°C）。
        #[arg(long, default_value_t = 1.0)]
        temp_tolerance: f32,
        /// 允许的最大转速相对差（百分比）。
        #[arg(long, default_value_t = 2.0)]
        rpm_tolerance: f32,
        /// 采几次（取每路的平均，减少风扇在动带来的抖动）。
        #[arg(long, default_value_t = 3)]
        samples: u32,
    },
    /// 用**纯 Rust 后端**探测芯片并打印读数（不需要 sidecar/.NET）。
    ///
    /// 这是自研后端的验收入口：它把"认出了哪颗芯片、读到了什么"直接打出来，
    /// 可以和 `hardware list`（LHM 后端）逐条对比。
    Probe {
        /// 把这次探测的寄存器对话录成 fixture（JSONL）。
        #[arg(long, value_name = "FILE")]
        record: Option<PathBuf>,
        /// 只试一个 LPC 槽（0 或 1）；省略则两个都试。
        #[arg(long)]
        slot: Option<u8>,
        /// 打印原始寄存器访问（排查"读到的值不对"时用）。
        #[arg(long)]
        trace: bool,
        /// 把两套候选温度寄存器都读出来（定"哪个寄存器才是这块板子的温度"）。
        ///
        /// 不同版本的 LHM 对同一颗芯片用不同的寄存器表，所以这个诊断很有用。
        #[arg(long)]
        dump_temps: bool,
    },
    /// 诊断：连得上吗？我的配置在这台机器上能用吗？
    Doctor {
        #[command(flatten)]
        source: ConfigSource,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Backend {
    /// 内置模拟硬件（无需 sidecar，不碰真实硬件）。
    Fake,
    /// LHM sidecar（需要 .NET）。
    Lhm,
    /// 纯 Rust 后端：自己通过 PawnIO 读 Super I/O（不需要 .NET）。
    Pawnio,
    /// Linux sysfs hwmon 后端。
    Hwmon,
    /// 自动选：Linux 上用 hwmon；Windows 上能打开纯 Rust 后端、而且这颗芯片的表验证过就用它，否则用 LHM。
    Auto,
}

/// 配置从哪来：显式路径 > 指定配置档 > 当前配置档（没有就建一个）。
#[derive(Debug, Clone, clap::Args)]
pub(crate) struct ConfigSource {
    /// 直接指定配置文件路径。
    #[arg(long, short = 'f', value_name = "FILE", conflicts_with = "profile")]
    path: Option<PathBuf>,
    /// 指定配置档名字（默认用当前配置档）。
    #[arg(long, short, value_name = "NAME")]
    profile: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum OutputFormat {
    Table,
    Csv,
    Json,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("错误：{error}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) type AnyResult = Result<(), Box<dyn std::error::Error>>;

/// sidecar 相关的全局设置。
///
/// 单独抽出来是为了避开"先借用 `cli`、再从 `cli.command` 里移动字段"的冲突。
#[derive(Debug, Clone)]
pub(crate) struct SidecarSettings {
    pipe: String,
    timeout: Duration,
    spawn: bool,
}

/// 控制面设置：怎么找到引擎。
#[derive(Debug, Clone)]
pub(crate) struct CtlSettings {
    pipe: PipeName,
    timeout: Duration,
    /// `--direct`：就算引擎在跑也直连硬件。
    direct: bool,
}

impl CtlSettings {
    /// 连上正在运行的引擎；连不上（或 `--direct`）返回 `None`。
    ///
    /// 刻意**不**重试：CLI 是交互式工具，"引擎没在跑"是一个正常且需要立刻
    /// 告诉用户的答案，不是需要等一等的错误。
    fn connect(&self) -> Option<CtlClient> {
        if self.direct {
            return None;
        }
        CtlClient::connect(&self.pipe, self.timeout).ok()
    }

    /// 起一个临时引擎之前要抢的锁。
    ///
    /// 抢不到说明"有引擎但连不上"（正在启动、或卡住了）—— 这时候**绝不能**
    /// 再起一个，否则两个引擎会互相把对方的写入判成外部篡改。
    fn take_engine_lock(&self) -> Result<EngineLock, Box<dyn std::error::Error>> {
        match EngineLock::try_acquire() {
            Ok(lock) => Ok(lock),
            Err(LockError::AlreadyRunning) => Err(format!(
                "已经有一个引擎在跑，但连不上它的控制面（{}）。\n                 它可能正在启动，或者卡住了。等一会儿再试；\n                 确认没有别的 limefan 进程的话，把 `limefan-service` 结束掉再重来。",
                self.pipe.as_str()
            )
            .into()),
            Err(error) => Err(error.into()),
        }
    }
}

fn run(cli: Cli) -> AnyResult {
    let store = match &cli.config_dir {
        Some(dir) => ProfileStore::open(dir.clone()),
        None => ProfileStore::discover(),
    };
    let sidecar = SidecarSettings {
        pipe: cli.sidecar_pipe.clone(),
        timeout: Duration::from_millis(cli.sidecar_timeout_ms),
        spawn: cli.spawn_sidecar,
    };
    let ctl = CtlSettings {
        pipe: PipeName::new(&cli.ctl_pipe)?,
        timeout: Duration::from_millis(cli.sidecar_timeout_ms.max(500)),
        direct: cli.direct,
    };
    // 引擎在跑吗？连一次就够，之后所有命令共用这条连接。
    let mut engine = ctl.connect();
    match cli.command {
        Command::Profile { command } => profile(&store, command),
        Command::Validate(source) => validate(&store, &source),
        Command::Show(source) => show(&store, &source),
        Command::ListSensors(source) => list_sensors(&store, &source),
        Command::Service { command } => service_command(&ctl, command),
        Command::Status { source } => status(&ctl, &store, &source),
        Command::Hardware { command } => hardware(&sidecar, engine.as_mut(), &store, command),
        Command::Sim { source, backend, apply, ticks, script, loops, format } => sim(
            &sidecar,
            &ctl,
            engine.as_mut(),
            &store,
            &source,
            backend,
            apply,
            ticks,
            script.as_deref(),
            loops,
            format,
        ),
        Command::Calibrate { id, all, yes, fast, save, profile, backend, interval_ms, quiet } => calibrate(
            &sidecar,
            &ctl,
            engine.as_mut(),
            &store,
            CalibrateRequest { id, all, yes, fast, save, profile, backend, interval_ms, quiet },
        ),
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
