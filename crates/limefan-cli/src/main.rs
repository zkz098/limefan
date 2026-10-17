// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 命令行工具。
//!
//! 现在提供三件事：
//!
//! * `profile`：管理 TOML 配置档（多套配置、记住当前用的那套）；
//! * `validate`：校验配置，把问题逐条列出来；
//! * `sim`：用模拟硬件跑控制环，逐 tick 看曲线和指令——**不需要真机**就能验证一份配置。
//!
//! ```text
//! limefan profile init                    # 写入示例配置并设为当前
//! limefan profile list                    # 看有哪些配置档
//! limefan profile path                    # 配置目录在哪
//! limefan validate                        # 校验当前配置
//! limefan sim --ticks 20                  # 用当前配置跑 20 个 tick
//! limefan sim --profile 渲染 --script temps.txt --format csv
//! ```
//!
//! 真实硬件后端（LibreHardwareMonitor sidecar / PawnIO）接上之后，会再补
//! `sample` / `set-duty` / `watch`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use limefan_config::{LimefanConfig, ProfileStore};
use limefan_core::{SensorId, Severity};
use limefan_engine::{Engine, Hardware as _, MockHardware, demo_config, hardware::inventory_of};

#[derive(Debug, Parser)]
#[command(
    name = "limefan",
    version,
    about = "风扇控制（开发版 CLI）",
    long_about = "配置档管理 + 配置校验 + 控制逻辑模拟。\n\
                  真实硬件后端尚未接入，sim 使用内置模拟硬件。"
)]
struct Cli {
    /// 覆盖配置目录（默认按平台约定，便携版可用它把配置放在程序旁边）。
    #[arg(long, global = true, value_name = "DIR")]
    config_dir: Option<PathBuf>,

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
    /// 用模拟硬件跑控制环，逐 tick 打印状态。
    Sim {
        #[command(flatten)]
        source: ConfigSource,
        /// 运行多少个 tick（1 tick = 1 秒）。
        #[arg(long, short, default_value_t = 15)]
        ticks: u64,
        /// 温度脚本文件；每行一个 tick。
        #[arg(long, short)]
        script: Option<PathBuf>,
        /// 脚本用完后是否循环。
        #[arg(long)]
        loops: bool,
        /// 输出格式。
        #[arg(long, default_value = "table")]
        format: OutputFormat,
    },
    /// 用一个示例配置看看模拟后端能提供什么。
    ListSensors(ConfigSource),
    /// 打印生效中的配置（迁移 + 规范化之后的形式）。
    Show(ConfigSource),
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
    Use {
        /// 配置档名字。
        name: String,
    },
    /// 重命名配置档。
    Rename { from: String, to: String },
    /// 删除配置档。
    Delete {
        name: String,
        /// 不询问确认。
        #[arg(long, short)]
        yes: bool,
    },
    /// 打印规范化后的完整 TOML（补全默认值之后的形式）。
    Show {
        /// 配置档名字；省略则用当前配置档。
        name: Option<String>,
    },
    /// 打印配置目录。
    Path,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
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

fn run(cli: Cli) -> AnyResult {
    let store = match cli.config_dir {
        Some(dir) => ProfileStore::open(dir),
        None => ProfileStore::discover(),
    };
    match cli.command {
        Command::Profile { command } => profile(&store, command),
        Command::Validate(source) => validate(&store, &source),
        Command::Sim { source, ticks, script, loops, format } => {
            sim(&store, &source, ticks, script.as_deref(), loops, format)
        }
        Command::ListSensors(source) => list_sensors(&store, &source),
        Command::Show(source) => show(&store, &source),
    }
}

// ------------------------------------------------------------------ profile

fn profile(store: &ProfileStore, command: ProfileCommand) -> AnyResult {
    match command {
        ProfileCommand::Init { name, force } => {
            let path = store.profile_path(&name)?;
            if path.exists() && !force {
                return Err(format!(
                    "{} 已存在；加 --force 覆盖它，或换个名字（limefan profile list 可以看现有配置档）",
                    path.display()
                )
                .into());
            }
            store.save(&name, &demo_config())?;
            store.set_current(Some(&name))?;
            println!("已写入 {}", path.display());
            println!("并设为当前配置档。里面的传感器 id 来自示例硬件，请按自己机器上的实际情况调整。");
            println!("用 `limefan list-sensors` 看可用的 id（接上真实后端后会列出真实硬件）。");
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
    /// 配置来自哪个文件（内存里的示例配置没有路径）。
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
            // 一个配置档都没有：不报错，直接用内置示例配置，让用户先把工具跑起来。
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
    let hardware = MockHardware::for_config(&resolved.config);
    let inventory = inventory_of(&hardware);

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
    let errors = issues.iter().filter(|i| i.severity == Severity::Error).count();
    println!("共 {} 条问题（{errors} 条错误）。", issues.len());
    if errors > 0 {
        return Err("配置存在错误".into());
    }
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
    println!("{:<44} {:<24} 种类", "标识", "名称");
    println!("{}", "-".repeat(80));
    for sensor in hardware.sensors() {
        let kind = match sensor.kind {
            limefan_core::SensorKind::Temperature => "温度",
            limefan_core::SensorKind::Rpm => "转速",
            limefan_core::SensorKind::Control => "控制",
            limefan_core::SensorKind::Other => "其他",
        };
        println!("{:<44} {:<24} {}", sensor.id, sensor.name, kind);
    }
    println!();
    println!("{:<44} {:<24} 配对转速", "控制点", "名称");
    println!("{}", "-".repeat(80));
    for control in hardware.controls() {
        println!(
            "{:<44} {:<24} {}",
            control.id,
            control.name,
            control.paired_rpm.unwrap_or_else(|| "—".into())
        );
    }
    println!();
    println!("提示：模拟硬件是按配置推导出来的。真实后端（LibreHardwareMonitor sidecar / PawnIO）尚未接入。");
    Ok(())
}

// ---------------------------------------------------------------------- sim

fn sim(
    store: &ProfileStore,
    source: &ConfigSource,
    ticks: u64,
    script_path: Option<&Path>,
    loops: bool,
    format: OutputFormat,
) -> AnyResult {
    let resolved = resolve(store, source)?;
    let hardware = MockHardware::for_config(&resolved.config);
    let mut hardware = hardware;
    if let Some(path) = script_path {
        let default_sensor = default_temperature_source(&resolved.config);
        let text = std::fs::read_to_string(path)?;
        hardware.set_script(parse_script(&text, &default_sensor), loops);
    }

    eprintln!("# 来源：{}", describe(&resolved));
    let mut engine = Engine::new(Box::new(hardware), resolved.config)?;
    for issue in engine.config_issues() {
        eprintln!("配置提示：{issue}");
    }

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
        OutputFormat::Csv => {
            println!("tick,temps,curves,controls");
        }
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
                let temps = snapshot
                    .temps
                    .iter()
                    .map(|(id, value)| format!("{id}={}", value.map_or("-".into(), |v| format!("{v:.2}"))))
                    .collect::<Vec<_>>()
                    .join(";");
                let curves = snapshot
                    .curves
                    .iter()
                    .map(|(name, value)| {
                        format!("{name}={}", value.map_or("-".into(), |v| format!("{v:.2}")))
                    })
                    .collect::<Vec<_>>()
                    .join(";");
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
                println!("{},\"{temps}\",\"{curves}\",\"{controls}\"", snapshot.seq);
            }
            OutputFormat::Json => {
                json_rows.push(serde_json::json!({
                    "tick": snapshot.seq,
                    "temps": snapshot.temps,
                    "curves": snapshot.curves,
                    "controls": snapshot.controls.iter().map(|c| serde_json::json!({
                        "id": c.id,
                        "command": c.command,
                        "hardwarePercent": c.hardware_percent,
                        "rpm": c.rpm,
                        "externalOverride": c.external_override,
                        "inAvoid": c.in_avoid,
                        "activated": c.activated,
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
        let frames = parse_script("# comment\n\n45\n", "/default");
        assert_eq!(frames.len(), 1);
    }

    #[test]
    fn default_temperature_source_prefers_curve_source() {
        let config = demo_config();
        assert_eq!(default_temperature_source(&config), "/amdcpu/0/temperature/0");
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
}
