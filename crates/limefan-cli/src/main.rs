// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 命令行工具。
//!
//! M0 阶段只有模拟后端，所以这个 CLI 现在是"控制逻辑的调试台"：
//!
//! ```text
//! limefan list-sensors              # 看看后端提供了什么
//! limefan demo --out limefan.json   # 生成一份示例配置
//! limefan validate limefan.json     # 校验配置
//! limefan sim --ticks 20            # 用示例硬件跑 20 个 tick
//! limefan sim --config my.json --script temps.txt --format csv
//! ```
//!
//! 到 M1/M2 接上真实后端后，会再补 `sample` / `set-duty` / `watch` 子命令。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use limefan_core::{SensorId, SensorKind, Severity};
use limefan_engine::{Engine, LimefanConfig, MockHardware, demo_config, hardware::Hardware as _};

#[derive(Debug, Parser)]
#[command(
    name = "limefan",
    version,
    about = "风扇控制（开发版 CLI）",
    long_about = "M0 阶段只带模拟后端：用来验证控制逻辑、跑配置回归、演示曲线行为。"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// 列出后端提供的传感器与控制点。
    ListSensors,
    /// 校验配置文件，打印问题列表。
    Validate {
        /// 配置文件路径。
        config: PathBuf,
    },
    /// 生成一份示例配置（与模拟硬件匹配）。
    Demo {
        /// 输出路径；省略则打印到标准输出。
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// 用模拟硬件跑控制环，逐 tick 打印状态。
    Sim {
        /// 配置文件；省略则使用内置示例配置。
        #[arg(long, short)]
        config: Option<PathBuf>,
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

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Command::ListSensors => list_sensors(),
        Command::Validate { config } => validate(&config),
        Command::Demo { out } => demo(out),
        Command::Sim { config, ticks, script, loops, format } => sim(config, ticks, script, loops, format),
    }
}

fn list_sensors() -> Result<(), Box<dyn std::error::Error>> {
    let hw = MockHardware::typical();
    println!("后端：{}（模拟）", hw.name());
    println!();
    println!("{:<44} {:<22} 种类", "标识", "名称");
    println!("{}", "-".repeat(80));
    for sensor in hw.sensors() {
        let kind = match sensor.kind {
            SensorKind::Temperature => "温度",
            SensorKind::Rpm => "转速",
            SensorKind::Control => "控制",
            SensorKind::Other => "其他",
        };
        println!("{:<44} {:<22} {}", sensor.id, sensor.name, kind);
    }
    println!();
    println!("{:<44} {:<22} 配对转速", "控制点", "名称");
    println!("{}", "-".repeat(80));
    for control in hw.controls() {
        println!(
            "{:<44} {:<22} {}",
            control.id,
            control.name,
            control.paired_rpm.unwrap_or_else(|| "—".into())
        );
    }
    println!();
    println!("提示：真实后端（LibreHardwareMonitor sidecar / PawnIO）在 M1/M2 接入。");
    Ok(())
}

fn validate(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let text = std::fs::read_to_string(path)?;
    let config = LimefanConfig::from_json(&text)?;

    let hw = MockHardware::typical();
    let mut inventory = limefan_engine::config::HardwareInventory::default();
    for sensor in hw.sensors() {
        match sensor.kind {
            SensorKind::Temperature => {
                inventory.temps.insert(sensor.id.clone());
            }
            SensorKind::Rpm => {
                inventory.rpms.insert(sensor.id.clone());
            }
            _ => {}
        }
    }
    for control in hw.controls() {
        inventory.add_control(&control.id, control.paired_rpm.as_deref());
    }

    let issues = config.validate(&inventory);
    println!(
        "{}：{} 条曲线，{} 个控制点，{} 个自定义传感器",
        path.display(),
        config.curves.len(),
        config.controls.len(),
        config.custom_sensors.len()
    );
    if issues.is_empty() {
        println!("没有发现问题。");
        return Ok(());
    }
    let errors = issues.iter().filter(|i| i.severity == Severity::Error).count();
    for issue in &issues {
        println!("  {issue}");
    }
    println!("共 {} 条问题（{errors} 条错误）。", issues.len());
    if errors > 0 {
        return Err("配置存在错误".into());
    }
    Ok(())
}

fn demo(out: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    let json = demo_config().to_json_pretty()?;
    match out {
        Some(path) => {
            std::fs::write(&path, json)?;
            println!("已写入 {}", path.display());
        }
        None => println!("{json}"),
    }
    Ok(())
}

fn sim(
    config_path: Option<PathBuf>,
    ticks: u64,
    script_path: Option<PathBuf>,
    loops: bool,
    format: OutputFormat,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = match &config_path {
        Some(path) => LimefanConfig::from_json(&std::fs::read_to_string(path)?)?,
        None => demo_config(),
    };

    let mut hardware = MockHardware::typical();
    if let Some(path) = &script_path {
        let script = parse_script(&std::fs::read_to_string(path)?);
        hardware.set_script(script, loops);
    }

    let mut engine = Engine::new(Box::new(hardware), config)?;

    for issue in engine.config_issues() {
        eprintln!("配置提示：{issue}");
    }

    match format {
        OutputFormat::Table => {
            println!("{:>4}  {:<10} {:<12} 控制点 → 指令%（实际% / RPM）", "tick", "CPU°C", "曲线");
            println!("{}", "-".repeat(96));
        }
        OutputFormat::Csv => {
            println!("tick,curve_cpu,curve_system,curve_case,ctl0_cmd,ctl0_hw,ctl0_rpm,ctl1_cmd");
        }
        OutputFormat::Json => {}
    }

    let mut json_rows = Vec::new();
    for _ in 0..ticks {
        let snapshot = engine.tick();
        let cpu = snapshot.temps.get("/amdcpu/0/temperature/0").copied().flatten();
        let curve = |name: &str| snapshot.curves.get(name).copied().flatten().unwrap_or(f32::NAN);
        match format {
            OutputFormat::Table => {
                let ctl = snapshot
                    .controls
                    .iter()
                    .map(|c| {
                        let cmd = c.command.map_or("—".to_string(), |v| format!("{v:.0}%"));
                        let hw = c.hardware_percent.map_or("—".to_string(), |v| format!("{v:.0}%"));
                        let rpm = c.rpm.map_or("—".to_string(), |v| format!("{v:.0}"));
                        let flag = if c.external_override { "!" } else { "" };
                        format!("{} {}→{} /{}{}", c.name, cmd, hw, rpm, flag)
                    })
                    .collect::<Vec<_>>()
                    .join("   ");
                println!(
                    "{:>4}  {:<10} {:<12} {}",
                    snapshot.seq,
                    cpu.map_or("—".to_string(), |v| format!("{v:.1}")),
                    format!("{:.0}/{:.0}/{:.0}", curve("CPU"), curve("System"), curve("Case")),
                    ctl
                );
                for error in &snapshot.errors {
                    println!("      ! {error}");
                }
            }
            OutputFormat::Csv => {
                let control = |index: usize| snapshot.controls.get(index);
                let c0 = control(0);
                let c1 = control(1);
                let num = |value: Option<f32>| value.map_or(String::new(), |v| format!("{v:.2}"));
                println!(
                    "{},{},{},{},{},{},{},{}",
                    snapshot.seq,
                    num(Some(curve("CPU"))),
                    num(Some(curve("System"))),
                    num(Some(curve("Case"))),
                    num(c0.and_then(|c| c.command)),
                    num(c0.and_then(|c| c.hardware_percent)),
                    num(c0.and_then(|c| c.rpm)),
                    num(c1.and_then(|c| c.command)),
                );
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

/// 解析温度脚本。
///
/// 每行一个 tick：
/// * 只写一个数字 → 作用于第一个温度传感器（`/amdcpu/0/temperature/0`）；
/// * `id=温度` 用 `;` 或 `,` 分隔可以同时设置多个；
/// * `id=-` 表示"读不到"；
/// * 空行或 `#` 开头的行会被忽略（如果整行都被忽略，脚本会少一帧）。
fn parse_script(text: &str) -> Vec<BTreeMap<SensorId, Option<f32>>> {
    const DEFAULT_SENSOR: &str = "/amdcpu/0/temperature/0";
    let mut frames = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut frame = BTreeMap::new();
        if let Ok(value) = line.parse::<f32>() {
            frame.insert(DEFAULT_SENSOR.to_string(), Some(value));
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
    fn plain_number_targets_cpu() {
        let frames = parse_script("50\n60.5\n");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["/amdcpu/0/temperature/0"], Some(50.0));
        assert_eq!(frames[1]["/amdcpu/0/temperature/0"], Some(60.5));
    }

    #[test]
    fn keyed_lines_accept_separators_and_missing() {
        let frames = parse_script("/a=1;/b=2\n/a=-; /b=3\n");
        assert_eq!(frames[0].len(), 2);
        assert_eq!(frames[1]["/a"], None);
        assert_eq!(frames[1]["/b"], Some(3.0));
    }

    #[test]
    fn comments_and_blanks_are_skipped() {
        let frames = parse_script("# comment\n\n45\n");
        assert_eq!(frames.len(), 1);
    }
}
