// SPDX-License-Identifier: GPL-3.0-or-later

use crate::*;

pub(crate) fn service_command(ctl: &CtlSettings, command: ServiceCommand) -> AnyResult {
    use limefan_service::task;

    if !task::is_supported() {
        return Err("计划任务只在 Windows 上有。这个平台上要常驻就自己跑：\n\
              limefan-service --daemon\n\
              （或者用 systemd / launchd 包一层）"
            .into());
    }

    match command {
        ServiceCommand::Status => {
            let task = current_task(None, 30)?;
            if task::is_installed(&task) {
                println!("开机自启：已装");
                println!("  {}", task.describe());
            } else {
                println!("开机自启：没装");
                println!("  装它：limefan service install");
            }
            println!();
            println!("引擎现在在跑吗？");
            if ctl.connect().is_some() {
                println!("  在跑（`limefan status` 看详情）");
            } else {
                println!("  没在跑");
            }
            Ok(())
        }
        ServiceCommand::Install { executable, delay_seconds, dry_run } => {
            let mut task = current_task(executable, delay_seconds)?;
            task.delay = Duration::from_secs(delay_seconds);
            if dry_run {
                println!("将要装一个计划任务：");
                println!("  名字      {}", task.name);
                println!("  启动      {}", task.command_line());
                println!("  触发      登录时（延迟 {} 秒）", delay_seconds);
                println!(
                    "  权限      {}",
                    if task.highest_privileges { "最高（写风扇寄存器必须）" } else { "普通" }
                );
                println!();
                println!("实际会执行的命令：");
                println!("  schtasks {}", task.create_args().join(" "));
                println!();
                println!("确认无误后去掉 --dry-run。");
                return Ok(());
            }
            let output = task::install(&task).map_err(|error| {
                format!(
                    "装计划任务失败：{error}\n\
                     常见原因：没有以管理员身份运行（装计划任务需要管理员）。"
                )
            })?;
            if !output.is_empty() {
                println!("{output}");
            }
            println!("已装：{}", task.describe());
            println!("下次登录时会自动开始控制（最高权限，不再弹 UAC）。");
            println!();
            println!("现在就想起？跑 `limefan-service --daemon`，或等一下重新登录。");
            Ok(())
        }
        ServiceCommand::Uninstall { dry_run } => {
            let task = current_task(None, 30)?;
            if dry_run {
                println!("将要删除计划任务 {}", task.name);
                println!("  schtasks {}", task.delete_args().join(" "));
                return Ok(());
            }
            if !task::is_installed(&task) {
                println!("没有装过（{}），不用删。", task.name);
                return Ok(());
            }
            let output = task::uninstall(&task)
                .map_err(|error| format!("删计划任务失败：{error}\n（删计划任务需要管理员）"))?;
            if !output.is_empty() {
                println!("{output}");
            }
            println!("已删除计划任务 {}。", task.name);
            println!("（正在跑的服务不会因此停下；要停就关掉那个窗口或结束进程。）");
            Ok(())
        }
    }
}

/// 构造"要装的那个任务"。
pub(crate) fn current_task(
    executable: Option<PathBuf>,
    _delay_seconds: u64,
) -> Result<limefan_service::TaskDefinition, Box<dyn std::error::Error>> {
    let executable = match executable {
        Some(path) => path,
        None => limefan_service::task::discover_service_executable().ok_or_else(|| {
            format!(
                "找不到服务可执行文件（{}）。它应当和本程序在同一个目录；\
                 也可以用 --executable 指定。",
                limefan_service::task::describe_expected_executable()
            )
        })?,
    };
    if !executable.is_file() {
        return Err(format!("{} 不存在", executable.display()).into());
    }
    // 服务自己会发现默认配置目录，所以任务里不需要 --config-dir
    Ok(limefan_service::TaskDefinition::for_service(executable, vec!["--daemon".to_string()]))
}

// ------------------------------------------------------------------- status

/// `limefan status`：引擎在跑吗？
///
/// 这是"平时到底有没有在控"这个问题的唯一答案来源，所以它必须同时说清三件事：
/// 引擎在不在、后端是谁、配置从哪来。
pub(crate) fn status(ctl: &CtlSettings, store: &ProfileStore, source: &ConfigSource) -> AnyResult {
    println!("控制面管道  {}", ctl.pipe.as_str());
    println!("引擎互斥体  {}", limefan_ctl::singleton::describe_location());
    println!();

    if ctl.direct {
        println!("（--direct：跳过引擎，直连硬件）");
        println!();
    }

    let connected = if ctl.direct { None } else { CtlClient::connect(&ctl.pipe, ctl.timeout).ok() };
    match connected {
        Some(mut client) => {
            let status = client.status()?;
            print_engine_status(&status);
            let snapshot = client.snapshot()?;
            print_running_controls(&snapshot, &status);
            Ok(())
        }
        None => {
            println!("引擎：没有在运行");
            if EngineLock::is_held_by_another() {
                println!("  ⚠ 但引擎互斥体被占着 —— 可能有一个引擎正在启动，或者卡住了。");
                println!("    过几秒再看；确认没有别的 limefan 进程的话，把它结束掉。");
            }
            println!();
            println!("让控制环常驻（推荐）：");
            println!("  limefan-service --daemon --backend lhm");
            println!();
            println!("只想临时控一会儿（退出即停止）：");
            println!("  limefan sim --backend lhm --apply --ticks 60");
            println!();
            println!("这份 CLI 将会用的配置：");
            match resolve(store, source) {
                Ok(resolved) => {
                    println!("  {}", describe(&resolved));
                    println!(
                        "  控制点 {} 个（启用 {} 个）、曲线 {} 条",
                        resolved.config.controls.len(),
                        resolved.config.controls.iter().filter(|c| c.enabled).count(),
                        resolved.config.curves.len()
                    );
                }
                Err(error) => println!("  ⚠ 读不到配置：{error}"),
            }
            Ok(())
        }
    }
}

pub(crate) fn print_engine_status(status: &StatusPayload) {
    println!("引擎：在运行");
    println!("  版本        {}", status.version);
    println!("  后端        {}", status.backend);
    println!(
        "  已跑        {} tick（约 {} 分 {} 秒）",
        status.ticks,
        status.uptime_seconds / 60,
        status.uptime_seconds % 60
    );
    println!("  控制点      {} 个（启用 {} 个）", status.control_count, status.enabled_controls);
    println!("  当前配置档  {}", status.current_profile.as_deref().unwrap_or("（无）"));
    match &status.calibration {
        Some(progress) => println!(
            "  正在校准    {}（{}%，已记录 {} 点）",
            progress.phase.label(),
            progress.current_percent,
            progress.points
        ),
        None => println!("  正在校准    无"),
    }
    if !status.warnings.is_empty() {
        println!("  提示：");
        for warning in &status.warnings {
            println!("    ⚠ {warning}");
        }
    }
}

/// 列出正在被控的控制点。这是"它到底在控什么"的答案。
pub(crate) fn print_running_controls(snapshot: &limefan_engine::Snapshot, status: &StatusPayload) {
    let active: Vec<&limefan_engine::ControlSnapshot> =
        snapshot.controls.iter().filter(|control| control.enabled).collect();
    if active.is_empty() {
        return;
    }
    println!();
    println!("控制点：");
    for control in active {
        let command = control.command.map_or("—".to_string(), |v| format!("{v:.0}%"));
        let hardware = control.hardware_percent.map_or("—".to_string(), |v| format!("{v:.0}%"));
        let rpm = control.rpm.map_or("—".to_string(), |v| format!("{v:.0} rpm"));
        let mode = if control.manual {
            "手动".to_string()
        } else {
            control.curve.clone().unwrap_or_else(|| "（未绑曲线）".to_string())
        };
        let mut flags = Vec::new();
        if control.external_override {
            flags.push("别的程序在写");
        }
        if control.in_avoid {
            flags.push("在回避区");
        }
        if !control.activated {
            flags.push("未接管");
        }
        let flags = if flags.is_empty() { String::new() } else { format!("  ⚠ {}", flags.join("、")) };
        println!("  {:<34} {:<10} 指令 {command:>4} → 硬件 {hardware:>4}  {rpm}{flags}", control.id, mode);
    }
    let _ = status;
}

// ------------------------------------------------------------------ profile

pub(crate) fn profile(store: &ProfileStore, command: ProfileCommand) -> AnyResult {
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
        ProfileCommand::ImportFancontrol { path, name, activate, force } => {
            import_fancontrol_profile(store, &path, &name, activate, force)
        }
        ProfileCommand::Path => {
            println!("{}", store.root().display());
            Ok(())
        }
    }
}

fn import_fancontrol_profile(
    store: &ProfileStore,
    path: &std::path::Path,
    name: &str,
    activate: bool,
    force: bool,
) -> AnyResult {
    if !force && store.list()?.iter().any(|p| p.name == name) {
        return Err(format!("配置档 `{name}` 已存在；加 --force 覆盖或用 --name 指定新名字").into());
    }
    let report = limefan_config::import_fancontrol_file(path)?;
    let saved = store.save(name, &report.config)?;
    if activate {
        store.set_current(Some(name))?;
    }
    println!(
        "已导入 FanControl 配置到 {}（{} 条曲线，{} 个控制点，{} 个自定义传感器，{} 条传感器覆写）",
        saved.display(),
        report.imported_curves,
        report.imported_controls,
        report.imported_custom_sensors,
        report.imported_overrides
    );
    for warning in &report.warnings {
        eprintln!("警告：{warning}");
    }
    if activate {
        println!("已切换当前配置档为 `{name}`");
    }
    Ok(())
}

// ------------------------------------------------------------- 配置来源解析

pub(crate) struct Resolved {
    pub(crate) path: Option<PathBuf>,
    pub(crate) config: LimefanConfig,
}

pub(crate) fn resolve(
    store: &ProfileStore,
    source: &ConfigSource,
) -> Result<Resolved, Box<dyn std::error::Error>> {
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

pub(crate) fn describe(resolved: &Resolved) -> String {
    match &resolved.path {
        Some(path) => path.display().to_string(),
        None => "<内置示例配置>".to_string(),
    }
}

// ---------------------------------------------------------------- validate

pub(crate) fn validate(store: &ProfileStore, source: &ConfigSource) -> AnyResult {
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

pub(crate) fn show(store: &ProfileStore, source: &ConfigSource) -> AnyResult {
    let resolved = resolve(store, source)?;
    if resolved.path.is_some() {
        eprintln!("# 来源：{}", describe(&resolved));
    }
    print!("{}", limefan_config::to_toml_string(&resolved.config)?);
    Ok(())
}

// ------------------------------------------------------------- list-sensors

pub(crate) fn list_sensors(store: &ProfileStore, source: &ConfigSource) -> AnyResult {
    let resolved = resolve(store, source)?;
    let hardware = MockHardware::for_config(&resolved.config);

    println!("后端：{}（模拟）", hardware.name());
    println!();
    print_sensor_table(&hardware.sensors(), &hardware.controls());
    println!();
    println!("提示：模拟硬件是按配置推导出来的。真实硬件用 `limefan hardware list`。");
    Ok(())
}

pub(crate) fn print_sensor_table(
    sensors: &[limefan_engine::SensorInfo],
    controls: &[limefan_engine::ControlInfo],
) {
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
pub(crate) fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

// ----------------------------------------------------------------- hardware
