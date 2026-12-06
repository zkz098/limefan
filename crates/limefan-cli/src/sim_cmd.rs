// SPDX-License-Identifier: GPL-3.0-or-later

use crate::*;

#[allow(clippy::too_many_arguments)]
pub(crate) fn sim(
    settings: &SidecarSettings,
    ctl: &CtlSettings,
    engine: Option<&mut CtlClient>,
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
    let backend = resolve_sim_backend(backend);

    match backend {
        Backend::Fake => sim_fake(resolved.config, script_path, loops, ticks, format),
        Backend::Auto => unreachable!("上面已经解析成具体后端"),
        Backend::Pawnio => {
            warn_ignored_script(script_path);
            let inputs = curve_inputs(&resolved.config);
            if apply && let Some(client) = engine {
                eprintln!("⚠ --apply：引擎已经在运行，将通过它执行（不会再起一个）。");
                return drive_through_engine(client, &resolved.config, ticks, format, &inputs);
            }
            if apply && !ctl.direct {
                let _lock = ctl.take_engine_lock()?;
            }
            let mut hardware = limefan_backend_pawnio::PawnioHardware::new();
            hardware.open()?;
            for warning in hardware.warnings() {
                eprintln!("  · {warning}");
            }
            run_sim_hardware(hardware, resolved.config, apply, ticks, format, &inputs)
        }
        Backend::Hwmon => {
            warn_ignored_script(script_path);
            let inputs = curve_inputs(&resolved.config);
            if apply && let Some(client) = engine {
                eprintln!("⚠ --apply：引擎已经在运行，将通过它执行（不会再起一个）。");
                return drive_through_engine(client, &resolved.config, ticks, format, &inputs);
            }
            if apply && !ctl.direct {
                let _lock = ctl.take_engine_lock()?;
            }
            let mut hardware = limefan_backend_hwmon::HwmonHardware::new();
            hardware.open()?;
            for warning in hardware.warnings() {
                eprintln!("  · {warning}");
            }
            run_sim_hardware(hardware, resolved.config, apply, ticks, format, &inputs)
        }
        Backend::Lhm => {
            warn_ignored_script(script_path);
            let inputs = curve_inputs(&resolved.config);
            if apply && let Some(client) = engine {
                eprintln!("⚠ --apply：引擎已经在运行，将通过它执行（不会再起一个）。");
                eprintln!("  这份配置会**临时**应用到引擎上，跑完自动放回原来的配置。");
                return drive_through_engine(client, &resolved.config, ticks, format, &inputs);
            }
            if apply && !ctl.direct {
                let _lock = ctl.take_engine_lock()?;
                return run_temp_engine(settings, resolved, ticks, format, inputs);
            }
            let session = open_session(settings)?;
            let _process_guard = session.process;
            run_sim_hardware(session.hardware, resolved.config, apply, ticks, format, &inputs)
        }
    }
}

fn resolve_sim_backend(backend: Backend) -> Backend {
    match backend {
        Backend::Auto => {
            if cfg!(target_os = "linux") {
                eprintln!("（--backend auto：Linux 平台选择 hwmon 后端）");
                return Backend::Hwmon;
            }
            let decision = limefan_backend_pawnio::hardware::decide_backend();
            eprintln!("（--backend auto：{}）", decision.reason);
            if decision.choice == limefan_backend_pawnio::hardware::BackendChoice::Pawnio {
                Backend::Pawnio
            } else {
                Backend::Lhm
            }
        }
        other => other,
    }
}

fn warn_ignored_script(script_path: Option<&Path>) {
    if script_path.is_some() {
        eprintln!("提示：--script 只对 --backend fake 有效，已忽略。");
    }
}

fn sim_fake(
    config: LimefanConfig,
    script_path: Option<&Path>,
    loops: bool,
    ticks: u64,
    format: OutputFormat,
) -> AnyResult {
    let mut hardware = MockHardware::for_config(&config);
    if let Some(path) = script_path {
        let default_sensor = default_temperature_source(&config);
        let text = std::fs::read_to_string(path)?;
        hardware.set_script(parse_script(&text, &default_sensor), loops);
    }
    let inputs = curve_inputs(&config);
    let mut engine = Engine::new(Box::new(hardware), config)?;
    print_issues(&engine);
    drive(&mut engine, ticks, format, &inputs)
}

fn run_sim_hardware<H: Hardware + 'static>(
    hardware: H,
    config: LimefanConfig,
    apply: bool,
    ticks: u64,
    format: OutputFormat,
    inputs: &std::collections::BTreeSet<String>,
) -> AnyResult {
    if apply {
        eprintln!("⚠ --apply：开始真实控制（退出时会把控制权交还固件）");
        let mut engine = Engine::new(Box::new(hardware), config)?;
        print_issues(&engine);
        drive(&mut engine, ticks, format, inputs)
    } else {
        eprintln!("（空跑模式：算出并打印，但不写寄存器。加 --apply 才真的控。）");
        let mut engine = Engine::new(Box::new(DryRunHardware::new(hardware)), config)?;
        print_issues(&engine);
        drive(&mut engine, ticks, format, inputs)?;
        println!();
        println!("空跑结束：没有写入任何寄存器。加 --apply 才会真的写。");
        Ok(())
    }
}

/// 自己起一个**临时**引擎跑一段（没有常驻引擎时）。
pub(crate) fn run_temp_engine(
    settings: &SidecarSettings,
    resolved: Resolved,
    ticks: u64,
    format: OutputFormat,
    inputs: std::collections::BTreeSet<String>,
) -> AnyResult {
    let session = open_session(settings)?;
    let _process_guard = session.process;
    eprintln!("⚠ --apply：开始真实控制（退出时会把控制权交还固件）");
    let mut engine = Engine::new(Box::new(session.hardware), resolved.config)?;
    print_issues(&engine);
    drive(&mut engine, ticks, format, &inputs)
}

/// 通过常驻引擎跑一段：临时应用这份配置，跑完放回原来的。
pub(crate) fn drive_through_engine(
    client: &mut CtlClient,
    config: &LimefanConfig,
    ticks: u64,
    format: OutputFormat,
    inputs: &std::collections::BTreeSet<String>,
) -> AnyResult {
    let previous = client.config_toml()?;
    let toml = limefan_config::to_toml_string(config)?;
    for issue in client.apply_config(&toml)? {
        eprintln!("  ! {issue}");
    }
    let result = watch_engine(client, config, ticks, format, inputs);

    // 无论跑得成不成，都要把引擎原来的配置放回去。
    match client.apply_config(&previous) {
        Ok(_) => println!("（已把引擎原来的配置放回）"),
        Err(error) => {
            eprintln!("⚠ 没能把引擎原来的配置放回：{error}");
            eprintln!("  请重启 limefan-service，或用 `limefan profile use NAME` 重新载入配置档。");
        }
    }
    result
}

pub(crate) fn print_issues(engine: &Engine) {
    for issue in engine.config_issues() {
        eprintln!("配置提示：{issue}");
    }
}

/// 曲线真正读的那些温度源。
///
/// 表格里的"曲线输入"一列必须只统计它们：一台机器上还有内存条的上限寄存器
/// （`Thermal Sensor Critical High Limit` = 85 °C）、未接的温度传感器（3 °C）……
/// 把它们算进来会让这一列毫无意义 —— 真机上第一跑就显示成 85.0。
pub(crate) fn curve_inputs(config: &LimefanConfig) -> std::collections::BTreeSet<String> {
    config
        .curves
        .iter()
        .filter_map(|curve| curve.config.temperature_source().cloned())
        .chain(config.custom_sensors.iter().map(|sensor| sensor.name.clone()))
        .collect()
}

pub(crate) fn drive(
    engine: &mut Engine,
    ticks: u64,
    format: OutputFormat,
    inputs: &std::collections::BTreeSet<String>,
) -> AnyResult {
    let all: Vec<(String, String)> =
        engine.controls_info().iter().map(|control| (control.id.clone(), control.name.clone())).collect();
    let config = engine.config();
    let mut printer = TablePrinter::new(&config, &all, format, inputs);
    printer.header();
    for _ in 0..ticks {
        printer.row(engine.tick());
    }
    printer.finish()
}

/// 通过**引擎**看控制环：逐 tick 取快照并打印。
///
/// 引擎在跑的时候，CLI 不驱动 tick —— 那是引擎宿主的时钟线程在做的事。
/// 这里只读快照，所以 `--apply` 的意思变成"让引擎临时按这份配置控一会儿"。
pub(crate) fn watch_engine(
    client: &mut CtlClient,
    config: &LimefanConfig,
    ticks: u64,
    format: OutputFormat,
    inputs: &std::collections::BTreeSet<String>,
) -> AnyResult {
    let first = client.snapshot()?;
    let all: Vec<(String, String)> =
        first.controls.iter().map(|control| (control.id.clone(), control.name.clone())).collect();
    let mut printer = TablePrinter::new(config, &all, format, inputs);
    printer.header();

    // 快照的 seq 是引擎的全局 tick 计数，这里只关心"看了几拍"。
    let mut seen = 0u64;
    while seen < ticks {
        let snapshot = client.snapshot()?;
        if snapshot.seq == first.seq && seen > 0 {
            // 引擎还没推进（tick 周期比我们的轮询长）：等下一拍。
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        seen += 1;
        printer.row(&snapshot);
        if seen < ticks {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    printer.finish()
}

/// 表格打印：三种格式共用同一份"这一 tick 显示什么"的逻辑。
pub(crate) struct TablePrinter<'a> {
    format: OutputFormat,
    /// (控制点 id, 列名)，只含启用了的控制点。
    columns: Vec<(String, String)>,
    inputs: &'a std::collections::BTreeSet<String>,
    hidden: usize,
    json_rows: Vec<serde_json::Value>,
    printed: u64,
}

impl<'a> TablePrinter<'a> {
    fn new(
        config: &LimefanConfig,
        all: &[(String, String)],
        format: OutputFormat,
        inputs: &'a std::collections::BTreeSet<String>,
    ) -> Self {
        // 只显示启用了的控制点：这张表说的是"控制环在做什么"，
        // 未启用的（例如 adopt 默认跳过的显卡风扇）出现在这里只会让人困惑。
        //
        // "是否启用"取自配置而不是快照：快照在第一个 tick 之前是空的，
        // 用它判断会把所有控制点都过滤掉（真机上第一跑就是空表）。
        let enabled: std::collections::BTreeSet<&str> =
            config.controls.iter().filter(|control| control.enabled).map(|c| c.id.as_str()).collect();
        let shown: Vec<(String, String)> =
            all.iter().filter(|(id, _)| enabled.contains(id.as_str())).cloned().collect();
        let labels = dedup_labels(
            &shown
                .iter()
                .map(|(id, name)| {
                    // 没有名字的控制点用 id 尾段，否则列头会是一串空白。
                    if name.is_empty() {
                        id.rsplit('/').next().unwrap_or(id).to_string()
                    } else {
                        name.clone()
                    }
                })
                .collect::<Vec<_>>(),
        );
        let columns: Vec<(String, String)> = shown.into_iter().map(|(id, _)| id).zip(labels).collect();
        let hidden = all.len().saturating_sub(columns.len());
        Self { format, columns, inputs, hidden, json_rows: Vec::new(), printed: 0 }
    }

    fn header(&mut self) {
        let labels: Vec<&str> = self.columns.iter().map(|(_, label)| label.as_str()).collect();
        match self.format {
            OutputFormat::Table => {
                println!(
                    "{:>4}  {:<8} {:<26} {}",
                    "tick",
                    "曲线输入",
                    "曲线（名字=输出）",
                    labels.join("   ")
                );
                println!("{}", "-".repeat(100));
                if self.hidden > 0 {
                    println!("（另有 {} 个未启用的控制点没有显示）", self.hidden);
                }
            }
            OutputFormat::Csv => println!("tick,temps,curves,controls"),
            OutputFormat::Json => {}
        }
    }

    fn row(&mut self, snapshot: &limefan_engine::Snapshot) {
        self.printed += 1;
        let temperature = snapshot
            .temps
            .iter()
            .filter(|(id, _)| self.inputs.is_empty() || self.inputs.contains(*id))
            .filter_map(|(_, value)| value.filter(|v| v.is_finite()))
            .fold(f32::NAN, f32::max);
        let curves = snapshot
            .curves
            .iter()
            .map(|(name, value)| format!("{name}={}", value.map_or("—".into(), |v| format!("{v:.0}"))))
            .collect::<Vec<_>>()
            .join(" ");
        let order: std::collections::BTreeMap<&str, usize> =
            self.columns.iter().enumerate().map(|(index, (id, _))| (id.as_str(), index)).collect();
        let mut by_column: Vec<Option<&limefan_engine::ControlSnapshot>> = vec![None; self.columns.len()];
        for control in &snapshot.controls {
            if let Some(index) = order.get(control.id.as_str()) {
                by_column[*index] = Some(control);
            }
        }

        match self.format {
            OutputFormat::Table => {
                let cells: Vec<String> = by_column
                    .iter()
                    .map(|control| match control {
                        None => "—".to_string(),
                        Some(control) => {
                            let command = control.command.map_or("—".into(), |v| format!("{v:.0}%"));
                            let hardware =
                                control.hardware_percent.map_or("—".into(), |v| format!("{v:.0}%"));
                            let rpm = control.rpm.map_or("—".into(), |v| format!("{v:.0}"));
                            let flag = if control.external_override {
                                "!"
                            } else if control.in_avoid {
                                "~"
                            } else {
                                ""
                            };
                            format!("{command}→{hardware} /{rpm}{flag}")
                        }
                    })
                    .collect();
                println!(
                    "{:>4}  {:<8} {:<26} {}",
                    self.printed,
                    if temperature.is_finite() { format!("{temperature:.1}") } else { "—".into() },
                    curves,
                    cells.join("   ")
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
                let controls = self
                    .columns
                    .iter()
                    .zip(by_column.iter())
                    .map(|((id, _), control)| {
                        format!(
                            "{id}={}",
                            control
                                .and_then(|control| control.command)
                                .map_or("-".into(), |v| format!("{v:.2}"))
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(";");
                println!(
                    "{},\"{}\",\"{}\",\"{controls}\"",
                    self.printed,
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
                self.json_rows.push(serde_json::json!({
                    "tick": self.printed,
                    "engineTick": snapshot.seq,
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

    fn finish(self) -> AnyResult {
        if self.format == OutputFormat::Json {
            println!("{}", serde_json::to_string_pretty(&self.json_rows)?);
        }
        Ok(())
    }
}

/// 表格里的控制点列名。
///
/// 用**名字**而不是 id 尾段：`/gpu-nvidia/0/control/1` 与
/// `/lpc/nct6701d/0/control/1` 的尾段都是 `ctl1`，真机上第一跑就撞了。
/// 名字仍然可能重复（用户改过名、厂商给同一个名字），所以再加一次去重。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn control_labels(controls: &[limefan_engine::ControlInfo]) -> Vec<String> {
    let names: Vec<String> = controls
        .iter()
        .map(|control| {
            if control.name.is_empty() {
                control.id.rsplit('/').next().unwrap_or(&control.id).to_string()
            } else {
                control.name.clone()
            }
        })
        .collect();
    dedup_labels(&names)
}

/// 名字去重：同名时加 `#2`、`#3`。
pub(crate) fn dedup_labels(names: &[String]) -> Vec<String> {
    let mut seen: BTreeMap<String, u32> = BTreeMap::new();
    names
        .iter()
        .map(|name| {
            let count = seen.entry(name.clone()).or_insert(0);
            *count += 1;
            if *count > 1 { format!("{name}#{count}") } else { name.clone() }
        })
        .collect()
}

/// 找一个"默认温度源"：脚本里只写一个数字时作用在它上面。
pub(crate) fn default_temperature_source(config: &LimefanConfig) -> String {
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
pub(crate) fn parse_script(text: &str, default_sensor: &str) -> Vec<BTreeMap<SensorId, Option<f32>>> {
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
