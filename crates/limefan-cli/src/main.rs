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
use limefan_core::{SensorId, Severity};
use limefan_engine::{
    DryRunHardware, Engine, Hardware as _, MockHardware, demo_config, hardware::inventory_of,
};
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
            let mut engine = Engine::new(Box::new(hardware), resolved.config)?;
            print_issues(&engine);
            drive(&mut engine, ticks, format)
        }
        Backend::Lhm => {
            if script_path.is_some() {
                eprintln!("提示：--script 只对 --backend fake 有效，已忽略。");
            }
            let session = open_session(settings)?;
            // sidecar 是我们拉起来的话，得让它活到引擎用完为止。
            let _process_guard = session.process;
            let hardware = session.hardware;
            if apply {
                eprintln!("⚠ --apply：开始真实控制（退出时会把控制权交还固件）");
                let mut engine = Engine::new(Box::new(hardware), resolved.config)?;
                print_issues(&engine);
                drive(&mut engine, ticks, format)
            } else {
                eprintln!("（空跑模式：算出并打印，但不写寄存器。加 --apply 才真的控。）");
                let mut engine = Engine::new(Box::new(DryRunHardware::new(hardware)), resolved.config)?;
                print_issues(&engine);
                drive(&mut engine, ticks, format)?;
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

fn drive(engine: &mut Engine, ticks: u64, format: OutputFormat) -> AnyResult {
    let control_labels: Vec<String> =
        engine.controls_info().iter().map(|control| control_label(&control.id)).collect();

    match format {
        OutputFormat::Table => {
            println!(
                "{:>4}  {:<8} {:<26} {}",
                "tick",
                "最高温度",
                "曲线（名字=输出）",
                control_labels.join("   ")
            );
            println!("{}", "-".repeat(100));
        }
        OutputFormat::Csv => println!("tick,temps,curves,controls"),
        OutputFormat::Json => {}
    }

    let mut json_rows = Vec::new();
    for _ in 0..ticks {
        let snapshot = engine.tick();
        let temperature = snapshot
            .temps
            .values()
            .filter_map(|value| value.filter(|v| v.is_finite()))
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

/// 表格里的短名字：用控制点 id 的最后一段（`/lpc/nct6687d/control/0` → `ctl0`）。
fn control_label(id: &str) -> String {
    format!("ctl{}", id.rsplit('/').next().unwrap_or(id))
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

    #[test]
    fn control_label_uses_the_last_id_segment() {
        assert_eq!(control_label("/lpc/nct6687d/control/0"), "ctl0");
        assert_eq!(control_label("bare"), "ctlbare");
    }

    #[test]
    fn readings_never_look_like_zero_when_they_are_missing() {
        assert_eq!(format_reading(None, "%.1 °C"), "读不到");
        assert_eq!(format_reading(Some(f32::NAN), "%.1 °C"), "读不到");
        assert_eq!(format_reading(Some(0.0), "%.0 rpm"), "0 rpm");
        assert_eq!(format_reading(Some(45.5), "%.1 °C"), "45.5 °C");
    }

    #[test]
    fn truncate_keeps_short_strings_intact() {
        assert_eq!(truncate("短", 5), "短");
        assert_eq!(truncate("一二三四五", 5), "一二三四五");
        assert_eq!(truncate("一二三四五六", 5), "一二三四…");
    }
}
