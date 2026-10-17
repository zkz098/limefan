// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 命令行工具。
//!
//! 四组能力：
//!
//! * `profile` —— 管理 TOML 配置档（多套配置、"当前用哪套"）；
//! * `validate` / `show` —— 校验与规范化配置，**不需要任何硬件**；
//! * `sim` —— 用模拟硬件或真实硬件跑控制环，逐 tick 看曲线与指令；
//! * `hardware` —— 直接与 LHM sidecar 对话：枚举传感器、读数、写占空比、诊断。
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
use limefan_core::{
    CalibrationAction, CalibrationInput, CalibrationOutcome, CalibrationScanner, ScannerOptions, SensorId,
    Severity,
};
use limefan_engine::{DryRunHardware, Engine, Hardware, MockHardware, demo_config, hardware::inventory_of};
use limefan_ipc::{DEFAULT_LHM_PIPE, PipeName};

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

#[derive(Debug, Subcommand)]
enum ProfileCommand {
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
    /// 打印配置目录。
    Path,
}

#[derive(Debug, Subcommand)]
enum HardwareCommand {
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
    /// 诊断：连得上吗？我的配置在这台机器上能用吗？
    Doctor {
        #[command(flatten)]
        source: ConfigSource,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Backend {
    /// 内置模拟硬件（无需 sidecar，不碰真实硬件）。
    Fake,
    /// LHM sidecar。
    Lhm,
}

/// 配置从哪来：显式路径 > 指定配置档 > 当前配置档（没有就建一个）。
#[derive(Debug, Clone, clap::Args)]
struct ConfigSource {
    /// 直接指定配置文件路径。
    #[arg(long, short = 'f', value_name = "FILE", conflicts_with = "profile")]
    path: Option<PathBuf>,
    /// 指定配置档名字（默认用当前配置档）。
    #[arg(long, short, value_name = "NAME")]
    profile: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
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

type AnyResult = Result<(), Box<dyn std::error::Error>>;

/// sidecar 相关的全局设置。
///
/// 单独抽出来是为了避开"先借用 `cli`、再从 `cli.command` 里移动字段"的冲突。
#[derive(Debug, Clone)]
struct SidecarSettings {
    pipe: String,
    timeout: Duration,
    spawn: bool,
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
    match cli.command {
        Command::Profile { command } => profile(&store, command),
        Command::Validate(source) => validate(&store, &source),
        Command::Show(source) => show(&store, &source),
        Command::ListSensors(source) => list_sensors(&store, &source),
        Command::Hardware { command } => hardware(&sidecar, &store, command),
        Command::Sim { source, backend, apply, ticks, script, loops, format } => {
            sim(&sidecar, &store, &source, backend, apply, ticks, script.as_deref(), loops, format)
        }
        Command::Calibrate { id, all, yes, fast, save, profile, backend, interval_ms, quiet } => calibrate(
            &sidecar,
            &store,
            CalibrateRequest { id, all, yes, fast, save, profile, backend, interval_ms, quiet },
        ),
    }
}

// ------------------------------------------------------------------ profile

fn profile(store: &ProfileStore, command: ProfileCommand) -> AnyResult {
    match command {
        ProfileCommand::Init { name, force } => {
            let path = store.profile_path(&name)?;
            if path.exists() && !force {
                return Err(format!(
                    "{} 已存在；加 --force 覆盖它，或换个名字（`limefan profile list` 看现有配置档）",
                    path.display()
                )
                .into());
            }
            store.save(&name, &demo_config())?;
            store.set_current(Some(&name))?;
            println!("已写入 {}", path.display());
            println!("并设为当前配置档。里面的传感器 id 来自示例硬件，请按自己机器上的实际情况调整。");
            println!("用 `limefan hardware list` 看真实硬件上的 id（需要先装了 sidecar）。");
            Ok(())
        }
        ProfileCommand::List => {
            let profiles = store.list()?;
            if profiles.is_empty() {
                println!("还没有任何配置档。用 `limefan profile init` 创建一个。");
                return Ok(());
            }
            println!("{:<22} {:>6} {:>8} {:>8}  状态", "名字", "曲线", "控制点", "自定义");
            println!("{}", "-".repeat(70));
            for info in profiles {
                let state = match &info.error {
                    Some(error) => format!("无法读取：{error}"),
                    None if info.current => "← 当前".to_string(),
                    None => String::new(),
                };
                let counts = if info.is_valid() {
                    (info.curves.to_string(), info.controls.to_string(), info.custom_sensors.to_string())
                } else {
                    ("-".into(), "-".into(), "-".into())
                };
                println!("{:<22} {:>6} {:>8} {:>8}  {}", info.name, counts.0, counts.1, counts.2, state);
            }
            Ok(())
        }
        ProfileCommand::Use { name } => {
            store.load(&name).map_err(|error| format!("找不到配置档 `{name}`：{error}"))?;
            store.set_current(Some(&name))?;
            println!("当前配置档：{name}");
            Ok(())
        }
        ProfileCommand::Rename { from, to } => {
            let path = store.rename(&from, &to)?;
            println!("已重命名为 {}", path.display());
            Ok(())
        }
        ProfileCommand::Delete { name, yes } => {
            if !yes {
                return Err("删除配置档需要 --yes 确认".into());
            }
            if store.delete(&name)? {
                println!("已删除配置档 `{name}`");
            } else {
                println!("没有名为 `{name}` 的配置档");
            }
            Ok(())
        }
        ProfileCommand::Show { name } => show(store, &ConfigSource { path: None, profile: name }),
        ProfileCommand::Path => {
            println!("{}", store.root().display());
            Ok(())
        }
    }
}

// ------------------------------------------------------------- 配置来源解析

struct Resolved {
    path: Option<PathBuf>,
    config: LimefanConfig,
}

fn resolve(store: &ProfileStore, source: &ConfigSource) -> Result<Resolved, Box<dyn std::error::Error>> {
    if let Some(path) = &source.path {
        return Ok(Resolved { path: Some(path.clone()), config: limefan_config::load(path)? });
    }
    if let Some(name) = &source.profile {
        let path = store.profile_path(name)?;
        return Ok(Resolved { path: Some(path), config: store.load(name)? });
    }
    match store.current()? {
        Some(name) => {
            let path = store.profile_path(&name)?;
            Ok(Resolved { path: Some(path), config: store.load(&name)? })
        }
        None => {
            eprintln!("还没有配置档，先使用内置示例配置。用 `limefan profile init` 保存成自己的配置。");
            Ok(Resolved { path: None, config: demo_config() })
        }
    }
}

fn describe(resolved: &Resolved) -> String {
    match &resolved.path {
        Some(path) => path.display().to_string(),
        None => "<内置示例配置>".to_string(),
    }
}

// ---------------------------------------------------------------- validate

fn validate(store: &ProfileStore, source: &ConfigSource) -> AnyResult {
    let resolved = resolve(store, source)?;
    let inventory = inventory_of(&MockHardware::for_config(&resolved.config));

    let issues = resolved.config.validate(&inventory);
    println!(
        "{}：{} 条曲线，{} 个控制点，{} 个自定义传感器",
        describe(&resolved),
        resolved.config.curves.len(),
        resolved.config.controls.len(),
        resolved.config.custom_sensors.len()
    );
    if issues.is_empty() {
        println!("没有发现问题。");
        return Ok(());
    }
    for issue in &issues {
        println!("  {issue}");
    }
    let errors = issues.iter().filter(|issue| issue.severity == Severity::Error).count();
    println!("共 {} 条问题（{errors} 条错误）。", issues.len());
    if errors > 0 {
        return Err("配置存在错误".into());
    }
    println!("提示：这只检查配置自身的自洽性。要确认 id 在本机存在，用 `limefan hardware doctor`。");
    Ok(())
}

fn show(store: &ProfileStore, source: &ConfigSource) -> AnyResult {
    let resolved = resolve(store, source)?;
    if resolved.path.is_some() {
        eprintln!("# 来源：{}", describe(&resolved));
    }
    print!("{}", limefan_config::to_toml_string(&resolved.config)?);
    Ok(())
}

// ------------------------------------------------------------- list-sensors

fn list_sensors(store: &ProfileStore, source: &ConfigSource) -> AnyResult {
    let resolved = resolve(store, source)?;
    let hardware = MockHardware::for_config(&resolved.config);

    println!("后端：{}（模拟）", hardware.name());
    println!();
    print_sensor_table(&hardware.sensors(), &hardware.controls());
    println!();
    println!("提示：模拟硬件是按配置推导出来的。真实硬件用 `limefan hardware list`。");
    Ok(())
}

fn print_sensor_table(sensors: &[limefan_engine::SensorInfo], controls: &[limefan_engine::ControlInfo]) {
    println!("{:<44} {:<24} {:<22} 种类", "标识", "名称", "来源");
    println!("{}", "-".repeat(100));
    let kind_name = |kind: limefan_core::SensorKind| match kind {
        limefan_core::SensorKind::Temperature => "温度",
        limefan_core::SensorKind::Rpm => "转速",
        limefan_core::SensorKind::Control => "控制",
        limefan_core::SensorKind::Other => "其他",
    };
    for sensor in sensors {
        println!(
            "{:<44} {:<24} {:<22} {}",
            sensor.id,
            truncate(&sensor.name, 24),
            truncate(&sensor.origin, 22),
            kind_name(sensor.kind)
        );
    }
    println!();
    println!("{:<44} {:<24} {:<22} 配对转速", "控制点", "名称", "来源");
    println!("{}", "-".repeat(100));
    for control in controls {
        println!(
            "{:<44} {:<24} {:<22} {}",
            control.id,
            truncate(&control.name, 24),
            truncate(&control.origin, 22),
            control.paired_rpm.as_deref().unwrap_or("—")
        );
    }
}

/// 中文字符宽度不算，所以这里只做一个粗略的截断，够看就行。
fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

// ----------------------------------------------------------------- hardware

/// 一个已连接的 sidecar 会话。`process` 存在时表示 sidecar 是我们拉起来的，
/// 析构时会把它关掉。
struct Session {
    process: Option<SidecarProcess>,
    hardware: LhmHardware,
}

fn open_session(settings: &SidecarSettings) -> Result<Session, Box<dyn std::error::Error>> {
    let pipe = PipeName::new(settings.pipe.clone())?;
    if settings.spawn {
        let Some(executable) = discover_executable() else {
            return Err(missing_executable_hint().into());
        };
        let (process, hardware) =
            SidecarProcess::start_if_needed(&executable, &pipe, Duration::from_secs(15))?;
        Ok(Session { process, hardware })
    } else {
        Ok(Session { process: None, hardware: connect_existing(&pipe, settings.timeout)? })
    }
}

fn hardware(settings: &SidecarSettings, store: &ProfileStore, command: HardwareCommand) -> AnyResult {
    match command {
        HardwareCommand::List => {
            let session = open_session(settings)?;
            println!("管道：{}", session.hardware.pipe());
            match session.hardware.driver() {
                Some(driver) => println!("sidecar：{driver}"),
                None => println!("sidecar：（未自述版本）"),
            }
            println!();
            print_sensor_table(&session.hardware.sensors(), &session.hardware.controls());
            let (temps, rpms, controls) = session.hardware.inventory().counts();
            println!();
            println!("共 {temps} 个温度源、{rpms} 个转速传感器、{controls} 个可写控制点。");
            for warning in session.hardware.warnings() {
                println!();
                println!("⚠ {warning}");
            }
            Ok(())
        }
        HardwareCommand::Snapshot => {
            let mut session = open_session(settings)?;
            let snapshot = session.hardware.refresh()?;
            print_snapshot(&snapshot);
            Ok(())
        }
        HardwareCommand::Watch { interval_ms, count } => {
            let mut session = open_session(settings)?;
            let interval = Duration::from_millis(interval_ms.max(50));
            let mut tick = 0u64;
            loop {
                if let Some(limit) = count
                    && tick >= limit
                {
                    break;
                }
                tick += 1;
                let snapshot = session.hardware.refresh()?;
                println!("--- 第 {tick} 次（{} ms 间隔）---", interval.as_millis());
                print_snapshot(&snapshot);
                if count.is_none_or(|limit| tick < limit) {
                    std::thread::sleep(interval);
                }
            }
            Ok(())
        }
        HardwareCommand::Set { id, percent, force, yes } => {
            if !(0.0..=100.0).contains(&percent) || !percent.is_finite() {
                return Err(format!("占空比必须落在 0..=100，收到 {percent}").into());
            }
            let mut session = open_session(settings)?;
            if !yes {
                println!("将要执行：把 {id} 设为 {percent}%{}", if force { "（强制写一次）" } else { "" });
                println!("没有实际写入。确认无误后加 --yes。");
                println!("（写 PWM 是这套软件里唯一有物理后果的操作，所以默认只做空跑。）");
                return Ok(());
            }
            session.hardware.set_percent(&id, percent, force)?;
            println!("已写入：{id} → {percent}%");
            let snapshot = session.hardware.refresh()?;
            print_snapshot(&snapshot);
            Ok(())
        }
        HardwareCommand::Restore { id, yes } => {
            let mut session = open_session(settings)?;
            if !yes {
                println!("将要执行：把 {id} 交还固件（BIOS 曲线 / 显卡 zero-RPM）。");
                println!("没有实际写入。确认无误后加 --yes。");
                return Ok(());
            }
            session.hardware.restore_default(&id)?;
            println!("已交还固件：{id}");
            Ok(())
        }
        HardwareCommand::Report => {
            let mut session = open_session(settings)?;
            println!("{}", session.hardware.fetch_report()?);
            Ok(())
        }
        HardwareCommand::Adopt { name, force, dry_run, include_gpu } => {
            let session = open_session(settings)?;
            let adopted = adopt_config(&session.hardware, include_gpu);
            let config = adopted.config;
            if dry_run {
                print!("{}", limefan_config::to_toml_string(&config)?);
                return Ok(());
            }
            let path = store.profile_path(&name)?;
            if path.exists() && !force {
                return Err(format!(
                    "{} 已存在；加 --force 覆盖它（当前内容会丢），或换 --name",
                    path.display()
                )
                .into());
            }
            store.save(&name, &config)?;
            store.set_current(Some(&name))?;
            println!("已按本机硬件生成配置：{}", path.display());
            println!();
            println!("挑到的温度源：");
            match &adopted.cpu_source {
                Some(id) => println!("  CPU  → {id}"),
                None => println!("  CPU  → （没找到像 CPU 的温度源）"),
            }
            match &adopted.board_source {
                Some(id) => println!("  主板 → {id}"),
                None => println!("  主板 → （没找到像主板的温度源）"),
            }
            println!();
            println!("注意：LHM 对不在它主板表里的板子只会给通用名字（`Temperature #1`…），");
            println!(
                "所以上面两个 id 是否真的对应 CPU 与主板，请用 `limefan hardware snapshot` 看数值确认。"
            );
            println!();
            let enabled = config.controls.iter().filter(|control| control.enabled).count();
            let skipped: Vec<&str> = config
                .controls
                .iter()
                .filter(|control| !control.enabled)
                .map(|control| control.id.as_str())
                .collect();
            println!(
                "{} 条曲线、{} 个控制点（全部绑到 `Case`，请按实际接线调整）",
                config.curves.len(),
                config.controls.len()
            );
            println!("其中 {enabled} 个已启用。");
            if !skipped.is_empty() {
                println!();
                println!(
                    "以下控制点**没有启用**（显卡风扇的通路还没在真机上验证过，想带上用 --include-gpu）："
                );
                for id in skipped {
                    println!("  {id}");
                }
            }
            println!();
            println!("下一步：`limefan hardware doctor` 检查，然后 `limefan sim --backend lhm` 空跑。");
            Ok(())
        }
        HardwareCommand::Doctor { source } => doctor(settings, store, &source),
    }
}

fn doctor(settings: &SidecarSettings, store: &ProfileStore, source: &ConfigSource) -> AnyResult {
    println!("== sidecar 连通性 ==");
    let session = match open_session(settings) {
        Ok(session) => session,
        Err(error) => {
            println!("✗ {error}");
            println!();
            println!("排查建议：");
            println!("  1. sidecar 需要能加载 LHM 的驱动（首次运行可能要装 PawnIO），并且需要管理员权限；");
            println!(
                "  2. `--spawn-sidecar` 会自动拉起，但可执行文件必须在本程序旁边或用 LIMEFAN_LHM_SIDECAR 指定；"
            );
            println!("  3. 用 `--sidecar-pipe NAME` 确认管道名与 sidecar 启动时用的一致。");
            return Err(error);
        }
    };
    println!("✓ 已连接（管道 {}）", session.hardware.pipe());
    if let Some(driver) = session.hardware.driver() {
        println!("  sidecar：{driver}");
    }
    for warning in session.hardware.warnings() {
        println!("  ⚠ {warning}");
    }

    let sensors = session.hardware.sensors();
    let controls = session.hardware.controls();
    let (temps, rpms, control_count) = session.hardware.inventory().counts();
    println!();
    println!("== 硬件清单 ==");
    println!("  {temps} 个温度源、{rpms} 个转速传感器、{control_count} 个可写控制点");
    for control in &controls {
        match &control.paired_rpm {
            Some(fan) => println!("  ✓ {} → {}", control.id, fan),
            None => println!(
                "  ⚠ {} 没有配对的转速传感器（起动脉冲会退化成「用步进硬爬」，功能仍可用）",
                control.id
            ),
        }
    }

    println!();
    println!("== 配置检查 ==");
    let resolved = match resolve(store, source) {
        Ok(resolved) => resolved,
        Err(error) => {
            println!("（跳过：读不到配置 —— {error}）");
            return Ok(());
        }
    };
    println!("配置：{}", describe(&resolved));
    let inventory = inventory_of(&session.hardware);
    let mut problems = 0usize;
    for curve in &resolved.config.curves {
        if let Some(source_id) = curve.config.temperature_source()
            && !inventory.temps.contains(source_id)
            && resolved.config.custom_sensor(source_id).is_none()
        {
            println!("  ✗ 曲线 `{}` 的温度源 `{source_id}` 在本机不存在", curve.name);
            problems += 1;
        }
    }
    for control in &resolved.config.controls {
        if !inventory.controls.contains(&control.id) {
            println!("  ✗ 控制点 `{}` 在本机不存在", control.id);
            problems += 1;
        }
        if let Some(paired) = &control.paired_rpm
            && !inventory.rpms.contains(paired)
        {
            println!("  ✗ 控制点 `{}` 配对的转速传感器 `{paired}` 在本机不存在", control.id);
            problems += 1;
        }
    }
    if problems == 0 {
        println!(
            "  ✓ 检查了 {} 条曲线的温度源与 {} 个控制点，id 在本机全部存在",
            resolved.config.curves.len(),
            resolved.config.controls.len()
        );
        println!();
        println!("可以先用空跑确认行为：`limefan sim --backend lhm --ticks 10`");
        println!("确认无误后再加 `--apply` 真的开始控。");
    } else {
        println!();
        println!("有 {problems} 处不匹配。用 `limefan hardware list` 抄正确的 id 进配置。");
        println!("（{sensors_count} 个只读传感器可用）", sensors_count = sensors.len());
    }
    Ok(())
}

fn print_snapshot(snapshot: &limefan_engine::HwSnapshot) {
    println!("温度：");
    for (id, value) in &snapshot.temps {
        println!("  {id:<44} {}", format_reading(*value, "%.1 °C"));
    }
    println!("转速：");
    for (id, value) in &snapshot.rpms {
        println!("  {id:<44} {}", format_reading(*value, "%.0 rpm"));
    }
    println!("占空比（硬件报告）：");
    for (id, value) in &snapshot.controls {
        println!("  {id:<44} {}", format_reading(*value, "%.0 %"));
    }
}

/// 读不到时打印"读不到"而不是 `0`——这两件事在语义上完全不同。
fn format_reading(value: Option<f32>, format: &str) -> String {
    match value {
        Some(value) if value.is_finite() => {
            let precision = format
                .trim_start_matches('%')
                .trim_end_matches(|c: char| !c.is_ascii_digit())
                .parse::<usize>()
                .unwrap_or(1);
            let _ = precision;
            let digits = format
                .split('.')
                .nth(1)
                .and_then(|rest| rest.chars().next())
                .and_then(|c| c.to_digit(10))
                .unwrap_or(1) as usize;
            let unit = format.rsplit(' ').next().unwrap_or("");
            format!("{value:.digits$} {unit}")
        }
        _ => "读不到".to_string(),
    }
}

// ---------------------------------------------------------------- adopt

/// 按本机硬件生成一份"能跑起来"的配置。
///
/// 目标不是生成一份完美的配置，而是**把用户从抄 id 里解放出来**：
/// 挑一个 CPU 温度源、一个主板温度源，全部控制点绑到两者的较大者。
/// 用户随后只需要按实际接线调曲线。
/// `adopt` 的结果：配置 + "它挑了哪个温度源"（generic 名字下用户看不出来）。
struct AdoptResult {
    config: LimefanConfig,
    cpu_source: Option<String>,
    board_source: Option<String>,
}

fn adopt_config(hardware: &LhmHardware, include_gpu: bool) -> AdoptResult {
    let sensors = hardware.sensors();
    let controls = hardware.controls();

    let mut curves = Vec::new();
    let mut referenced = Vec::new();

    let cpu_pick = pick_temperature(&sensors, TemperatureRole::Cpu).map(|sensor| sensor.id.clone());
    let board_pick = pick_temperature(&sensors, TemperatureRole::Board).map(|sensor| sensor.id.clone());

    if let Some(cpu) = pick_temperature(&sensors, TemperatureRole::Cpu) {
        curves.push(limefan_config::CurveEntry {
            name: "CPU".into(),
            mode: limefan_core::CommandMode::Percent,
            config: limefan_core::CurveConfig::Graph(limefan_core::GraphConfig {
                points: vec![
                    limefan_core::CurvePoint::new(40.0, 20.0),
                    limefan_core::CurvePoint::new(60.0, 45.0),
                    limefan_core::CurvePoint::new(70.0, 70.0),
                    limefan_core::CurvePoint::new(85.0, 100.0),
                ],
                temperature_source: cpu.id.clone(),
                hysteresis: limefan_core::HysteresisConfig::default(),
            }),
        });
        referenced.push("CPU".to_string());
    }
    if let Some(board) = pick_temperature(&sensors, TemperatureRole::Board) {
        curves.push(limefan_config::CurveEntry {
            name: "Board".into(),
            mode: limefan_core::CommandMode::Percent,
            config: limefan_core::CurveConfig::Linear(limefan_core::LinearConfig {
                min_temp: 35.0,
                max_temp: 65.0,
                min_speed: 30.0,
                max_speed: 80.0,
                temperature_source: board.id.clone(),
                hysteresis: limefan_core::HysteresisConfig::default(),
            }),
        });
        referenced.push("Board".to_string());
    }

    let default_curve = match referenced.len() {
        0 => None,
        1 => Some(referenced[0].clone()),
        _ => {
            curves.push(limefan_config::CurveEntry {
                name: "Case".into(),
                mode: limefan_core::CommandMode::Percent,
                config: limefan_core::CurveConfig::Mix(limefan_core::MixConfig {
                    function: limefan_core::MixFunction::Max,
                    curves: referenced.clone(),
                }),
            });
            Some("Case".to_string())
        }
    };

    // 默认**不启用 GPU 控制点**：显卡风扇的控制通路（NVAPI/ADLX）与主板完全不同，
    // 有各自的最小占空比、0-RPM 交还逻辑，而且我们还没在真机上验证过。
    // 第一次上机应当只碰主板风扇；想带上 GPU 用 `--include-gpu`。
    let configs = controls
        .iter()
        .map(|control| {
            let gpu = is_gpu_control(&control.id);
            limefan_core::ControlConfig {
                id: control.id.clone(),
                name: control.name.clone(),
                enabled: default_curve.is_some() && (include_gpu || !gpu),
                curve: default_curve.clone(),
                paired_rpm: control.paired_rpm.clone(),
                ..Default::default()
            }
        })
        .collect();

    AdoptResult {
        config: LimefanConfig { curves, controls: configs, ..Default::default() },
        cpu_source: cpu_pick,
        board_source: board_pick,
    }
}

/// 这个控制点是不是显卡风扇。
///
/// 按 id 前缀判断而不是看名字：`/gpu-nvidia/0/control/1`、`/gpu-amd/0/control/0`。
/// 名字是厂商型号，不可靠（也可能被用户改名）。
fn is_gpu_control(id: &str) -> bool {
    id.starts_with("/gpu-") || id.contains("/gpu/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemperatureRole {
    Cpu,
    Board,
}

/// 从一堆温度源里挑一个最像"CPU"或"主板"的。
///
/// 打分而不是硬编码 id，因为 LHM 的命名在不同平台上不一样
/// （`/amdcpu/0/temperature/2`、`/intelcpu/0/temperature/0`、
/// 主板是 `/lpc/nct6687d/temperature/0` 或 `/lpc/it8688e/temperature/1`……）。
fn pick_temperature(
    sensors: &[limefan_engine::SensorInfo],
    role: TemperatureRole,
) -> Option<&limefan_engine::SensorInfo> {
    let score = |sensor: &limefan_engine::SensorInfo| -> i32 {
        let id = sensor.id.to_ascii_lowercase();
        let name = sensor.name.to_ascii_lowercase();
        // GPU 温度两种角色都不要。这一条必须放在加分之前算清楚：
        // "GPU Core" 里的 "core" 会被 CPU 规则当成核心温度加分。
        let mut score = if id.contains("gpu") || name.contains("gpu") { -50 } else { 0 };
        match role {
            TemperatureRole::Cpu => {
                if id.starts_with("/amdcpu/") || id.starts_with("/intelcpu/") {
                    score += 100;
                }
                if name.contains("package") {
                    score += 30;
                }
                if name.contains("tctl") || name.contains("tdie") {
                    score += 25;
                }
                if name.contains("core") {
                    score += 15;
                }
                if id.contains("temperature/0") {
                    score += 5;
                }
            }
            TemperatureRole::Board => {
                if id.starts_with("/lpc/") {
                    score += 100;
                }
                if name.contains("system") || name.contains("motherboard") {
                    score += 30;
                }
                if name.contains("chipset") {
                    score += 20;
                }
            }
        }
        score
    };

    // 同分时取**下标最小**的那个。
    // `max_by_key` 在并列时返回最后一个 —— 那会让"主板温度"落到
    // `/lpc/.../temperature/6` 这种任意下标上（真机上第一次跑就是这样）。
    // LHM 的通用布局里下标越小越可能是 SYSTIN/主板，所以取第一个。
    let mut best: Option<&limefan_engine::SensorInfo> = None;
    let mut best_score = 0;
    for sensor in sensors.iter().filter(|sensor| sensor.kind == limefan_core::SensorKind::Temperature) {
        let value = score(sensor);
        if value > best_score {
            best_score = value;
            best = Some(sensor);
        }
    }
    best
}

// ------------------------------------------------------------------ calibrate

#[derive(Debug)]
struct CalibrateRequest {
    id: Option<String>,
    all: bool,
    yes: bool,
    fast: bool,
    save: bool,
    profile: Option<String>,
    backend: Backend,
    interval_ms: u64,
    quiet: bool,
}

/// 校准需要写 PWM 且会把风扇拉到满速，所以单独走一条路径，不经过引擎。
fn calibrate(settings: &SidecarSettings, store: &ProfileStore, request: CalibrateRequest) -> AnyResult {
    if !request.yes {
        println!("校准会真的驱动风扇，包括短时间拉到满速。");
        println!("期间请勿让机器处于高负载（满速是为了量出上限，但低占空比阶段散热会变弱）。");
        println!();
        println!("将要校准的控制点：");
        println!("  {}", request.id.as_deref().unwrap_or("（用 --all：配置里全部启用的控制点）"));
        println!();
        println!("确认无误后加 --yes。");
        return Ok(());
    }
    if request.id.is_none() && !request.all {
        return Err("要么给一个控制点 id，要么加 --all".into());
    }
    if request.all && request.id.is_some() {
        return Err("--all 与具体 id 只能选一个".into());
    }

    let resolved = resolve(store, &ConfigSource { path: None, profile: request.profile.clone() })?;
    let targets = pick_targets(&resolved.config, &request)?;
    if targets.is_empty() {
        return Err("没有可校准的控制点（需要已启用、且配对转速传感器存在）".into());
    }

    let options = if request.fast { ScannerOptions::fast() } else { ScannerOptions::default() };
    let interval = Duration::from_millis(request.interval_ms.max(50));
    if request.interval_ms < 1000 {
        println!("⚠ 间隔 {} ms 小于 1000 ms：扫描更快，但风扇转速可能还没稳定下来，", request.interval_ms);
        println!("  扫出来的表只适合验证链路是否通，不适合长期使用（也别 --save）。");
    }
    if request.fast {
        println!("⚠ --fast：稳定性判定更松、每级等得更短，同样只建议用来先跑通链路。");
    }

    let (process, mut hardware) = open_calibration_hardware(settings, request.backend, &resolved.config)?;
    let _process_guard = process;
    // 先枚举一次，拿到每个控制点配对的转速传感器 id。
    let paired: BTreeMap<String, String> = hardware
        .controls()
        .into_iter()
        .filter_map(|control| control.paired_rpm.map(|rpm| (control.id, rpm)))
        .collect();

    let mut results: Vec<(String, CalibrationOutcome)> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for (control_id, label) in &targets {
        let Some(rpm_id) = paired.get(control_id) else {
            failures.push(format!("{control_id} 没有配对的转速传感器，无法校准"));
            continue;
        };
        println!();
        println!("=== 校准 {label}（{control_id}）===");
        println!("配对转速：{rpm_id}");
        match run_one_calibration(&mut *hardware, control_id, rpm_id, options, interval, request.quiet) {
            Ok(outcome) => {
                print_outcome(&outcome);
                results.push((control_id.clone(), outcome));
            }
            Err(error) => {
                println!("✗ 中止：{error}");
                failures.push(format!("{control_id}：{error}"));
            }
        }
    }

    // 无论成功失败，都把控制权交还固件：校准过程中我们是手动驱动的。
    for (control_id, _) in &targets {
        let _ = hardware.restore_default(control_id);
    }

    if request.save && !results.is_empty() {
        let mut config = resolved.config.clone();
        for (control_id, outcome) in &results {
            if let Some(control) = config.controls.iter_mut().find(|c| &c.id == control_id) {
                control.calibration = outcome.table();
                control.start_percent = outcome.start_percent;
                control.stop_percent = outcome.stop_percent;
            }
        }
        let name = match &request.profile {
            Some(name) => name.clone(),
            None => store.current()?.ok_or("没有当前配置档；用 --profile NAME 指定一个")?,
        };
        let path = store.save(&name, &config)?;
        println!();
        println!("已把 {} 个控制点的校准写回 {}", results.len(), path.display());
    } else if request.save {
        println!();
        println!("（没有成功的校准结果，配置未改动）");
    }

    if !failures.is_empty() {
        println!();
        println!("以下控制点没有校准成功：");
        for failure in &failures {
            println!("  ✗ {failure}");
        }
        return Err("部分校准失败".into());
    }
    Ok(())
}

/// 校准用的硬件：`--backend fake` 时是内存里的模拟硬件。
///
/// 模拟后端让整条校准链路（状态机 + CLI 交互 + 写回配置）能在没有风扇的机器上跑通，
/// 包括"风扇会停转 → 需要找启动点"这条真机上最难复现的路径。
/// 校准用的硬件句柄 + 可选的 sidecar 进程守卫。
type CalibrationHardware = (Option<SidecarProcess>, Box<dyn Hardware>);

fn open_calibration_hardware(
    settings: &SidecarSettings,
    backend: Backend,
    config: &LimefanConfig,
) -> Result<CalibrationHardware, Box<dyn std::error::Error>> {
    match backend {
        Backend::Fake => {
            let mut hardware = MockHardware::for_config(config);
            hardware.open()?;
            Ok((None, Box::new(hardware)))
        }
        Backend::Lhm => {
            let session = open_session(settings)?;
            Ok((session.process, Box::new(session.hardware)))
        }
    }
}

/// 挑出要校准的控制点：`--all` 取配置里全部启用的；否则取指定的那一个。
fn pick_targets(
    config: &LimefanConfig,
    request: &CalibrateRequest,
) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
    if let Some(id) = &request.id {
        let label = config
            .controls
            .iter()
            .find(|control| &control.id == id)
            .map_or_else(|| id.clone(), |control| control.name.clone());
        return Ok(vec![(id.clone(), label)]);
    }
    Ok(config
        .controls
        .iter()
        .filter(|control| control.enabled)
        .map(|control| {
            let label = if control.name.is_empty() { control.id.clone() } else { control.name.clone() };
            (control.id.clone(), label)
        })
        .collect())
}

/// 驱动一个控制点的完整扫描。返回结果或中止原因。
fn run_one_calibration(
    hardware: &mut dyn Hardware,
    control_id: &str,
    rpm_id: &str,
    options: ScannerOptions,
    interval: Duration,
    quiet: bool,
) -> Result<CalibrationOutcome, Box<dyn std::error::Error>> {
    let (mut scanner, mut action) = CalibrationScanner::start(options);
    let mut last_phase = None;
    let mut ticks = 0u32;

    loop {
        match action {
            CalibrationAction::Wait => {}
            CalibrationAction::Set { percent } => {
                hardware.set_percent(&control_id.to_string(), percent, false)?;
            }
            CalibrationAction::Done(outcome) => return Ok(outcome),
            CalibrationAction::Aborted(reason) => return Err(reason.to_string().into()),
        }

        let progress = scanner.progress();
        if !quiet {
            let phase_changed = last_phase != Some(progress.phase);
            last_phase = Some(progress.phase);
            if phase_changed {
                println!();
                println!("  [{:>4}s] {}", progress.elapsed_ticks, progress.phase.label());
            }
            let rpm = read_rpm(hardware, rpm_id);
            println!(
                "  [{:>4}s] {:>5.0}% → {:>6}   已记录 {} 点",
                progress.elapsed_ticks,
                progress.current_percent,
                rpm.map_or("读不到".to_string(), |value| format!("{value:.0} rpm")),
                progress.points
            );
        }

        std::thread::sleep(interval);
        let rpm = read_rpm(hardware, rpm_id);
        action = scanner.step(CalibrationInput { rpm, cancelled: false });
        ticks = ticks.saturating_add(1);
        if ticks > 5000 {
            return Err("扫描步数超出上限（状态机可能没在推进）".into());
        }
    }
}

fn read_rpm(hardware: &mut dyn Hardware, rpm_id: &str) -> Option<f32> {
    hardware.refresh().ok().and_then(|snapshot| snapshot.rpms.get(rpm_id).copied().flatten())
}

fn print_outcome(outcome: &CalibrationOutcome) {
    println!();
    if !outcome.is_usable() {
        println!("⚠ 这次扫描不足以组成可用的校准表（至少需要 2 个点且最高转速大于最低转速）。");
    }
    println!("扫到的表（% → RPM）：");
    for point in outcome.table() {
        println!("  {:>4}% → {:>6} rpm", point.percent, point.rpm);
    }
    println!();
    println!(
        "转速范围：{} – {} rpm；启动点 {}%；停止点 {}%",
        outcome.min_rpm, outcome.max_rpm, outcome.start_percent as i64, outcome.stop_percent as i64
    );
    for warning in &outcome.warnings {
        println!("⚠ {warning}");
    }
}

// ---------------------------------------------------------------------- sim

#[allow(clippy::too_many_arguments)]
fn sim(
    settings: &SidecarSettings,
    store: &ProfileStore,
    source: &ConfigSource,
    backend: Backend,
    apply: bool,
    ticks: u64,
    script_path: Option<&Path>,
    loops: bool,
    format: OutputFormat,
) -> AnyResult {
    let resolved = resolve(store, source)?;
    eprintln!("# 来源：{}", describe(&resolved));

    match backend {
        Backend::Fake => {
            let mut hardware = MockHardware::for_config(&resolved.config);
            if let Some(path) = script_path {
                let default_sensor = default_temperature_source(&resolved.config);
                let text = std::fs::read_to_string(path)?;
                hardware.set_script(parse_script(&text, &default_sensor), loops);
            }
            let inputs = curve_inputs(&resolved.config);
            let mut engine = Engine::new(Box::new(hardware), resolved.config)?;
            print_issues(&engine);
            drive(&mut engine, ticks, format, &inputs)
        }
        Backend::Lhm => {
            if script_path.is_some() {
                eprintln!("提示：--script 只对 --backend fake 有效，已忽略。");
            }
            let session = open_session(settings)?;
            // sidecar 是我们拉起来的话，得让它活到引擎用完为止。
            let _process_guard = session.process;
            let hardware = session.hardware;
            let inputs = curve_inputs(&resolved.config);
            if apply {
                eprintln!("⚠ --apply：开始真实控制（退出时会把控制权交还固件）");
                let mut engine = Engine::new(Box::new(hardware), resolved.config)?;
                print_issues(&engine);
                drive(&mut engine, ticks, format, &inputs)
            } else {
                eprintln!("（空跑模式：算出并打印，但不写寄存器。加 --apply 才真的控。）");
                let mut engine = Engine::new(Box::new(DryRunHardware::new(hardware)), resolved.config)?;
                print_issues(&engine);
                drive(&mut engine, ticks, format, &inputs)?;
                println!();
                println!("空跑结束：没有写入任何寄存器。加 --apply 才会真的写。");
                Ok(())
            }
        }
    }
}

fn print_issues(engine: &Engine) {
    for issue in engine.config_issues() {
        eprintln!("配置提示：{issue}");
    }
}

/// 曲线真正读的那些温度源。
///
/// 表格里的"曲线输入"一列必须只统计它们：一台机器上还有内存条的上限寄存器
/// （`Thermal Sensor Critical High Limit` = 85 °C）、未接的温度传感器（3 °C）……
/// 把它们算进来会让这一列毫无意义 —— 真机上第一跑就显示成 85.0。
fn curve_inputs(config: &LimefanConfig) -> std::collections::BTreeSet<String> {
    config
        .curves
        .iter()
        .filter_map(|curve| curve.config.temperature_source().cloned())
        .chain(config.custom_sensors.iter().map(|sensor| sensor.name.clone()))
        .collect()
}

fn drive(
    engine: &mut Engine,
    ticks: u64,
    format: OutputFormat,
    inputs: &std::collections::BTreeSet<String>,
) -> AnyResult {
    // 只显示启用了的控制点：这张表说的是"控制环在做什么"，
    // 未启用的（例如 adopt 默认跳过的显卡风扇）出现在这里只会让人困惑。
    //
    // "是否启用"取自配置而不是快照：快照在第一个 tick 之前是空的，
    // 用它判断会把所有控制点都过滤掉（真机上第一跑就是空表）。
    let enabled_ids: std::collections::BTreeSet<String> = engine
        .config()
        .controls
        .iter()
        .filter(|control| control.enabled)
        .map(|control| control.id.clone())
        .collect();
    let active: Vec<limefan_engine::ControlInfo> =
        engine.controls_info().iter().filter(|control| enabled_ids.contains(&control.id)).cloned().collect();
    let active_ids: std::collections::BTreeSet<&str> =
        active.iter().map(|control| control.id.as_str()).collect();
    let labels = control_labels(&active);
    let hidden = engine.controls_info().len().saturating_sub(active.len());

    match format {
        OutputFormat::Table => {
            println!("{:>4}  {:<8} {:<26} {}", "tick", "曲线输入", "曲线（名字=输出）", labels.join("   "));
            println!("{}", "-".repeat(100));
            if hidden > 0 {
                println!("（另有 {hidden} 个未启用的控制点没有显示）");
            }
        }
        OutputFormat::Csv => println!("tick,temps,curves,controls"),
        OutputFormat::Json => {}
    }

    let mut json_rows = Vec::new();
    for _ in 0..ticks {
        let snapshot = engine.tick();
        let temperature = snapshot
            .temps
            .iter()
            .filter(|(id, _)| inputs.is_empty() || inputs.contains(*id))
            .filter_map(|(_, value)| value.filter(|v| v.is_finite()))
            .fold(f32::NAN, f32::max);
        let curves = snapshot
            .curves
            .iter()
            .map(|(name, value)| format!("{name}={}", value.map_or("—".into(), |v| format!("{v:.0}"))))
            .collect::<Vec<_>>()
            .join(" ");

        match format {
            OutputFormat::Table => {
                let controls = snapshot
                    .controls
                    .iter()
                    .filter(|control| active_ids.contains(control.id.as_str()))
                    .map(|control| {
                        let command = control.command.map_or("—".into(), |v| format!("{v:.0}%"));
                        let hardware = control.hardware_percent.map_or("—".into(), |v| format!("{v:.0}%"));
                        let rpm = control.rpm.map_or("—".into(), |v| format!("{v:.0}"));
                        let flag = if control.external_override {
                            "!"
                        } else if control.in_avoid {
                            "~"
                        } else {
                            ""
                        };
                        format!("{command}→{hardware} /{rpm}{flag}")
                    })
                    .collect::<Vec<_>>()
                    .join("   ");
                println!(
                    "{:>4}  {:<8} {:<26} {}",
                    snapshot.seq,
                    if temperature.is_finite() { format!("{temperature:.1}") } else { "—".into() },
                    curves,
                    controls
                );
                for error in &snapshot.errors {
                    println!("      ! {error}");
                }
            }
            OutputFormat::Csv => {
                let join = |map: &BTreeMap<SensorId, Option<f32>>| {
                    map.iter()
                        .map(|(id, value)| {
                            format!("{id}={}", value.map_or("-".into(), |v| format!("{v:.2}")))
                        })
                        .collect::<Vec<_>>()
                        .join(";")
                };
                let controls = snapshot
                    .controls
                    .iter()
                    .filter(|control| active_ids.contains(control.id.as_str()))
                    .map(|control| {
                        format!(
                            "{}={}",
                            control.id,
                            control.command.map_or("-".into(), |v| format!("{v:.2}"))
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(";");
                println!(
                    "{},\"{}\",\"{}\",\"{controls}\"",
                    snapshot.seq,
                    join(&snapshot.temps),
                    snapshot
                        .curves
                        .iter()
                        .map(|(name, value)| format!(
                            "{name}={}",
                            value.map_or("-".into(), |v| format!("{v:.2}"))
                        ))
                        .collect::<Vec<_>>()
                        .join(";")
                );
            }
            OutputFormat::Json => {
                json_rows.push(serde_json::json!({
                    "tick": snapshot.seq,
                    "temps": snapshot.temps,
                    "curves": snapshot.curves,
                    "controls": snapshot.controls.iter().map(|control| serde_json::json!({
                        "id": control.id,
                        "command": control.command,
                        "hardwarePercent": control.hardware_percent,
                        "rpm": control.rpm,
                        "externalOverride": control.external_override,
                        "inAvoid": control.in_avoid,
                        "activated": control.activated,
                    })).collect::<Vec<_>>(),
                }));
            }
        }
    }
    if format == OutputFormat::Json {
        println!("{}", serde_json::to_string_pretty(&json_rows)?);
    }
    Ok(())
}

/// 表格里的控制点列名。
///
/// 用**名字**而不是 id 尾段：`/gpu-nvidia/0/control/1` 与
/// `/lpc/nct6701d/0/control/1` 的尾段都是 `ctl1`，真机上第一跑就撞了。
/// 名字仍然可能重复（用户改过名、厂商给同一个名字），所以再加一次去重。
fn control_labels(controls: &[limefan_engine::ControlInfo]) -> Vec<String> {
    let mut seen: BTreeMap<String, u32> = BTreeMap::new();
    controls
        .iter()
        .map(|control| {
            let base = if control.name.is_empty() {
                control.id.rsplit('/').next().unwrap_or(&control.id).to_string()
            } else {
                control.name.clone()
            };
            let count = seen.entry(base.clone()).or_insert(0);
            *count += 1;
            if *count > 1 { format!("{base}#{count}") } else { base }
        })
        .collect()
}

/// 找一个"默认温度源"：脚本里只写一个数字时作用在它上面。
fn default_temperature_source(config: &LimefanConfig) -> String {
    for curve in &config.curves {
        if let Some(source) = curve.config.temperature_source() {
            return source.clone();
        }
    }
    for sensor in &config.custom_sensors {
        if let Some((first, _)) = sensor.config.sources().split_first() {
            return (*first).clone();
        }
    }
    "/cpu/temperature/0".to_string()
}

/// 解析温度脚本。
///
/// 每行一个 tick：
/// * 只写一个数字 → 作用于 `default_sensor`；
/// * `id=温度` 用 `;` 或 `,` 分隔可以同时设置多个；
/// * `id=-` 表示"读不到"；
/// * 空行或 `#` 开头的行会被忽略。
fn parse_script(text: &str, default_sensor: &str) -> Vec<BTreeMap<SensorId, Option<f32>>> {
    let mut frames = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut frame = BTreeMap::new();
        if let Ok(value) = line.parse::<f32>() {
            frame.insert(default_sensor.to_string(), Some(value));
        } else {
            for pair in line.split([';', ',']) {
                let pair = pair.trim();
                if pair.is_empty() {
                    continue;
                }
                let Some((id, value)) = pair.split_once('=') else { continue };
                let value = value.trim();
                let parsed = if value == "-" { None } else { value.parse::<f32>().ok() };
                frame.insert(id.trim().to_string(), parsed);
            }
        }
        if !frame.is_empty() {
            frames.push(frame);
        }
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_number_targets_the_default_sensor() {
        let frames = parse_script("50\n60.5\n", "/cpu/temp");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["/cpu/temp"], Some(50.0));
        assert_eq!(frames[1]["/cpu/temp"], Some(60.5));
    }

    #[test]
    fn keyed_lines_accept_separators_and_missing() {
        let frames = parse_script("/a=1;/b=2\n/a=-; /b=3\n", "/default");
        assert_eq!(frames[0].len(), 2);
        assert_eq!(frames[1]["/a"], None);
        assert_eq!(frames[1]["/b"], Some(3.0));
    }

    #[test]
    fn comments_and_blanks_are_skipped() {
        assert_eq!(parse_script("# c\n\n45\n", "/d").len(), 1);
    }

    #[test]
    fn default_temperature_source_prefers_curve_source() {
        assert_eq!(default_temperature_source(&demo_config()), "/amdcpu/0/temperature/0");
    }

    #[test]
    fn default_temperature_source_falls_back_to_custom_sensor() {
        let config = LimefanConfig {
            custom_sensors: vec![limefan_config::CustomSensorEntry::new(
                "avg",
                limefan_core::CustomSensorConfig::TimeAverage { sensor: "/x/temp".into(), window: 3 },
            )],
            ..Default::default()
        };
        assert_eq!(default_temperature_source(&config), "/x/temp");
    }

    #[test]
    fn default_temperature_source_has_a_last_resort() {
        assert_eq!(default_temperature_source(&LimefanConfig::empty()), "/cpu/temperature/0");
    }

    fn control_info(id: &str, name: &str) -> limefan_engine::ControlInfo {
        limefan_engine::ControlInfo {
            id: id.into(),
            name: name.into(),
            origin: "测试硬件".into(),
            paired_rpm: None,
            supports_restore: true,
        }
    }

    #[test]
    fn control_labels_prefer_names_and_never_collide() {
        let controls = vec![
            control_info("/gpu-nvidia/0/control/1", "GPU Fan"),
            control_info("/lpc/nct6701d/0/control/0", "Fan #1"),
            control_info("/lpc/nct6701d/0/control/1", "Fan #2"),
        ];
        assert_eq!(control_labels(&controls), vec!["GPU Fan", "Fan #1", "Fan #2"]);
    }

    #[test]
    fn control_labels_disambiguate_duplicate_names() {
        // 真机上撞过的是 id 尾段（两个 ctl1），名字也可能撞
        let controls = vec![
            control_info("/a/control/0", "Fan"),
            control_info("/b/control/0", "Fan"),
            control_info("/c/control/0", ""),
        ];
        assert_eq!(control_labels(&controls), vec!["Fan", "Fan#2", "0"]);
    }

    #[test]
    fn curve_inputs_only_lists_what_the_curves_read() {
        let config = LimefanConfig {
            curves: vec![
                limefan_config::CurveEntry::new(
                    "CPU",
                    limefan_core::CurveConfig::Graph(limefan_core::GraphConfig {
                        points: vec![
                            limefan_core::CurvePoint::new(40.0, 20.0),
                            limefan_core::CurvePoint::new(80.0, 100.0),
                        ],
                        temperature_source: "/amdcpu/0/temperature/2".into(),
                        ..Default::default()
                    }),
                ),
                limefan_config::CurveEntry::new(
                    "Case",
                    limefan_core::CurveConfig::Mix(limefan_core::MixConfig {
                        function: limefan_core::MixFunction::Max,
                        curves: vec!["CPU".into()],
                    }),
                ),
            ],
            ..Default::default()
        };
        let inputs = curve_inputs(&config);
        assert_eq!(inputs.len(), 1);
        assert!(inputs.contains("/amdcpu/0/temperature/2"));
        // 内存条的上限寄存器、未接的温度传感器都不该被算进来
        assert!(!inputs.contains("/memory/dimm/1/temperature/5"));
    }

    #[test]
    fn readings_never_look_like_zero_when_they_are_missing() {
        assert_eq!(format_reading(None, "%.1 °C"), "读不到");
        assert_eq!(format_reading(Some(f32::NAN), "%.1 °C"), "读不到");
        assert_eq!(format_reading(Some(0.0), "%.0 rpm"), "0 rpm");
        assert_eq!(format_reading(Some(45.5), "%.1 °C"), "45.5 °C");
    }

    fn sensor(id: &str, name: &str, kind: limefan_core::SensorKind) -> limefan_engine::SensorInfo {
        limefan_engine::SensorInfo { id: id.into(), name: name.into(), origin: "测试硬件".into(), kind }
    }

    #[test]
    fn adopt_prefers_the_cpu_package_temperature() {
        let sensors = vec![
            sensor("/lpc/nct6687d/temperature/0", "System", limefan_core::SensorKind::Temperature),
            sensor("/amdcpu/0/temperature/2", "Core (Tctl/Tdie)", limefan_core::SensorKind::Temperature),
            sensor("/gpu-nvidia/0/temperature/0", "GPU Core", limefan_core::SensorKind::Temperature),
        ];
        let picked = pick_temperature(&sensors, TemperatureRole::Cpu).unwrap();
        assert_eq!(picked.id, "/amdcpu/0/temperature/2");
    }

    #[test]
    fn adopt_prefers_a_board_temperature_and_ignores_the_gpu() {
        let sensors = vec![
            sensor("/amdcpu/0/temperature/2", "Core (Tctl/Tdie)", limefan_core::SensorKind::Temperature),
            sensor("/lpc/nct6687d/temperature/1", "Motherboard", limefan_core::SensorKind::Temperature),
            sensor("/gpu-nvidia/0/temperature/0", "GPU Core", limefan_core::SensorKind::Temperature),
        ];
        let picked = pick_temperature(&sensors, TemperatureRole::Board).unwrap();
        assert_eq!(picked.id, "/lpc/nct6687d/temperature/1");
    }

    #[test]
    fn adopt_ignores_non_temperature_sensors() {
        let sensors = vec![
            sensor("/lpc/nct6687d/fan/0", "CPU Fan", limefan_core::SensorKind::Rpm),
            sensor("/lpc/nct6687d/control/0", "CPU Fan", limefan_core::SensorKind::Control),
        ];
        assert!(pick_temperature(&sensors, TemperatureRole::Cpu).is_none());
        assert!(pick_temperature(&sensors, TemperatureRole::Board).is_none());
    }

    #[test]
    fn adopt_returns_nothing_when_no_temperature_looks_like_the_role() {
        // 只有 GPU 温度：既不是 CPU 也不是主板
        let sensors =
            vec![sensor("/gpu-nvidia/0/temperature/0", "GPU Core", limefan_core::SensorKind::Temperature)];
        assert!(pick_temperature(&sensors, TemperatureRole::Cpu).is_none());
        assert!(pick_temperature(&sensors, TemperatureRole::Board).is_none());
    }

    #[test]
    fn gpu_controls_are_recognised_by_id() {
        assert!(is_gpu_control("/gpu-nvidia/0/control/1"));
        assert!(is_gpu_control("/gpu-amd/0/control/0"));
        assert!(is_gpu_control("/gpu/0/control/0"));
        assert!(!is_gpu_control("/lpc/nct6701d/0/control/0"));
        assert!(!is_gpu_control("/lpc/it8688e/0/control/3"));
    }

    #[test]
    fn adopt_picks_the_first_temperature_on_a_tie() {
        // 全是 /lpc/ 主板温度、名字都没有关键字 → 同分，应当取下标最小的那个
        let sensors = vec![
            sensor("/lpc/nct6701d/0/temperature/1", "Temperature #1", limefan_core::SensorKind::Temperature),
            sensor("/lpc/nct6701d/0/temperature/4", "Temperature #4", limefan_core::SensorKind::Temperature),
            sensor("/lpc/nct6701d/0/temperature/6", "Temperature #6", limefan_core::SensorKind::Temperature),
        ];
        let picked = pick_temperature(&sensors, TemperatureRole::Board).unwrap();
        assert_eq!(picked.id, "/lpc/nct6701d/0/temperature/1");
    }

    #[test]
    fn truncate_keeps_short_strings_intact() {
        assert_eq!(truncate("短", 5), "短");
        assert_eq!(truncate("一二三四五", 5), "一二三四五");
        assert_eq!(truncate("一二三四五六", 5), "一二三四…");
    }
}
