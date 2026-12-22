// SPDX-License-Identifier: GPL-3.0-or-later
//! `limefan service` 子命令：支持 Windows 计划任务、Windows SCM 服务与 Linux systemd 服务化。

use std::path::PathBuf;
use std::time::Duration;

use limefan_service::{
    SystemdUnitDefinition, TaskDefinition, WindowsServiceDefinition, systemd, task, win_service,
};

use crate::{AnyResult, CtlSettings, ServiceCommand, ServiceMode};

pub(crate) fn service_command(ctl: &CtlSettings, command: ServiceCommand) -> AnyResult {
    match command {
        ServiceCommand::Status { mode } => run_status(ctl, resolve_mode(mode)),
        ServiceCommand::Install {
            mode,
            executable,
            delay_seconds,
            backend,
            config_dir,
            udev_group,
            start,
            dry_run,
        } => run_install(
            resolve_mode(mode),
            executable,
            delay_seconds,
            backend,
            config_dir,
            udev_group,
            start,
            dry_run,
        ),
        ServiceCommand::Uninstall { mode, dry_run } => run_uninstall(resolve_mode(mode), dry_run),
        ServiceCommand::Start { mode } => run_start(resolve_mode(mode)),
        ServiceCommand::Stop { mode } => run_stop(resolve_mode(mode)),
    }
}

fn resolve_mode(mode: ServiceMode) -> ServiceMode {
    match mode {
        ServiceMode::Auto => {
            if cfg!(target_os = "linux") {
                ServiceMode::Systemd
            } else {
                ServiceMode::Task
            }
        }
        other => other,
    }
}

fn resolve_executable(executable: Option<PathBuf>) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let exe = match executable {
        Some(path) => path,
        None => task::discover_service_executable().ok_or_else(|| {
            format!(
                "找不到服务可执行文件（{}）。它应当和本程序在同一个目录；也可以用 --executable 指定。",
                task::describe_expected_executable()
            )
        })?,
    };
    if !exe.is_file() {
        return Err(format!("{} 不存在", exe.display()).into());
    }
    Ok(exe)
}

fn run_status(ctl: &CtlSettings, mode: ServiceMode) -> AnyResult {
    match mode {
        ServiceMode::Task => {
            if !task::is_supported() {
                return Err("计划任务模式仅在 Windows 上可用；Linux 请使用 `--mode systemd`".into());
            }
            let def = current_task(None)?;
            if task::is_installed(&def) {
                println!("开机自启（计划任务）：已装\n  {}", def.describe());
            } else {
                println!("开机自启（计划任务）：没装\n  装它：limefan service install --mode task");
            }
        }
        ServiceMode::WinService => {
            if !win_service::is_supported() {
                return Err("Windows 服务模式仅在 Windows 上可用；Linux 请使用 `--mode systemd`".into());
            }
            let def = current_win_service(None, None, None)?;
            if win_service::is_installed(&def) {
                println!("Windows 服务 (SCM)：已注册\n  {}", def.describe());
            } else {
                println!("Windows 服务 (SCM)：未注册\n  装它：limefan service install --mode win-service");
            }
        }
        ServiceMode::Systemd => {
            if !systemd::is_supported() {
                return Err("systemd 模式仅在 Linux 上可用".into());
            }
            let def = current_systemd(None, None, None, None)?;
            if systemd::is_installed(&def) {
                println!("Linux systemd 服务：已安装\n  {}", def.describe());
            } else {
                println!("Linux systemd 服务：未安装\n  装它：sudo limefan service install --mode systemd");
            }
        }
        ServiceMode::Auto => unreachable!(),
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

#[allow(clippy::too_many_arguments)]
fn run_install(
    mode: ServiceMode,
    executable: Option<PathBuf>,
    delay_seconds: u64,
    backend: Option<String>,
    config_dir: Option<PathBuf>,
    udev_group: Option<String>,
    start: bool,
    dry_run: bool,
) -> AnyResult {
    match mode {
        ServiceMode::Task => install_task(executable, delay_seconds, start, dry_run),
        ServiceMode::WinService => install_win_service(executable, backend, config_dir, start, dry_run),
        ServiceMode::Systemd => install_systemd(executable, backend, config_dir, udev_group, dry_run),
        ServiceMode::Auto => unreachable!(),
    }
}

fn install_task(executable: Option<PathBuf>, delay_seconds: u64, start: bool, dry_run: bool) -> AnyResult {
    if !dry_run && !task::is_supported() {
        return Err("计划任务仅在 Windows 上支持；加 --dry-run 可预览命令".into());
    }
    let mut def = current_task(executable)?;
    def.delay = Duration::from_secs(delay_seconds);
    if dry_run {
        println!(
            "将要装一个计划任务：\n  名字  {}\n  启动  {}\n  命令  schtasks {}",
            def.name,
            def.command_line(),
            def.create_args().join(" ")
        );
        if start {
            println!("  运行  schtasks {}", def.run_args().join(" "));
        }
        return Ok(());
    }
    let out = task::install(&def).map_err(|e| format!("装计划任务失败：{e}\n常见原因：需要管理员权限。"))?;
    if !out.is_empty() {
        println!("{out}");
    }
    println!("已装：{}", def.describe());
    if start {
        let start_out = task::start(&def).map_err(|e| format!("启动计划任务失败：{e}"))?;
        if !start_out.is_empty() {
            println!("{start_out}");
        }
        println!("已触发启动计划任务 {}。", def.name);
    }
    Ok(())
}

fn install_win_service(
    executable: Option<PathBuf>,
    backend: Option<String>,
    config_dir: Option<PathBuf>,
    start: bool,
    dry_run: bool,
) -> AnyResult {
    if !dry_run && !win_service::is_supported() {
        return Err("Windows 服务模式仅在 Windows 上支持；加 --dry-run 可预览命令".into());
    }
    let def = current_win_service(executable, backend, config_dir)?;
    if dry_run {
        println!("将要注册 Windows 服务 (SCM)：");
        println!("  服务名  {}", def.name);
        println!("  命令行  {}", def.bin_path());
        println!("  注册    sc.exe {}", def.create_args().join(" "));
        println!("  恢复    sc.exe {}", def.failure_args().join(" "));
        if start {
            println!("  启动    sc.exe {}", def.start_args().join(" "));
        }
        return Ok(());
    }
    let out = win_service::install(&def)
        .map_err(|e| format!("注册 Windows 服务失败：{e}\n常见原因：需要管理员权限。"))?;
    if !out.is_empty() {
        println!("{out}");
    }
    println!("已注册 Windows 服务：{}", def.describe());
    if start {
        let start_out = win_service::start(&def).map_err(|e| format!("启动 Windows 服务失败：{e}"))?;
        if !start_out.is_empty() {
            println!("{start_out}");
        }
        println!("已请求启动 Windows 服务 {}。", def.name);
    } else {
        println!("立即启动：limefan service start --mode win-service");
    }
    Ok(())
}

fn install_systemd(
    executable: Option<PathBuf>,
    backend: Option<String>,
    config_dir: Option<PathBuf>,
    udev_group: Option<String>,
    dry_run: bool,
) -> AnyResult {
    if !dry_run && !systemd::is_supported() {
        return Err("systemd 服务仅在 Linux 上支持；加 --dry-run 可预览单元文件".into());
    }
    let def = current_systemd(executable, backend, config_dir, udev_group)?;
    if dry_run {
        println!("# 将要写入 {}", def.unit_path.display());
        println!("{}", def.render_unit());
        if let Some(group) = &def.udev_group {
            println!("# 将要写入 {}", systemd::UDEV_RULES_PATH);
            println!("{}", SystemdUnitDefinition::render_udev_rules(group));
        }
        return Ok(());
    }
    let out = systemd::install(&def)
        .map_err(|e| format!("安装 systemd 服务失败：{e}\n常见原因：需要 sudo / root 权限。"))?;
    if !out.is_empty() {
        println!("{out}");
    }
    println!("已安装并启动 systemd 服务：{}", def.describe());
    Ok(())
}

fn run_uninstall(mode: ServiceMode, dry_run: bool) -> AnyResult {
    match mode {
        ServiceMode::Task => {
            let def = current_task(None)?;
            if dry_run {
                println!("将要删除计划任务：schtasks {}", def.delete_args().join(" "));
                return Ok(());
            }
            if !task::is_installed(&def) {
                println!("没有装过（{}），不用删。", def.name);
                return Ok(());
            }
            let out = task::uninstall(&def).map_err(|e| format!("删计划任务失败：{e}"))?;
            if !out.is_empty() {
                println!("{out}");
            }
            println!("已删除计划任务 {}。", def.name);
            Ok(())
        }
        ServiceMode::WinService => {
            let def = WindowsServiceDefinition::for_service("limefan-service.exe", Vec::new());
            if dry_run {
                println!("将要卸载 Windows 服务：sc.exe {}", def.delete_args().join(" "));
                return Ok(());
            }
            let out = win_service::uninstall(&def).map_err(|e| format!("卸载 Windows 服务失败：{e}"))?;
            if !out.is_empty() {
                println!("{out}");
            }
            println!("已卸载 Windows 服务 {}。", def.name);
            Ok(())
        }
        ServiceMode::Systemd => {
            let def = SystemdUnitDefinition::for_service("limefan-service", "hwmon", None);
            if dry_run {
                println!("将要卸载 systemd 服务：{}（{}）", def.unit_name, def.unit_path.display());
                return Ok(());
            }
            let out = systemd::uninstall(&def).map_err(|e| format!("卸载 systemd 服务失败：{e}"))?;
            if !out.is_empty() {
                println!("{out}");
            }
            println!("已卸载 systemd 服务 {}。", def.unit_name);
            Ok(())
        }
        ServiceMode::Auto => unreachable!(),
    }
}

fn run_start(mode: ServiceMode) -> AnyResult {
    match mode {
        ServiceMode::Task => {
            if !task::is_supported() {
                return Err("计划任务模式仅在 Windows 上可用；Linux 请使用 `--mode systemd`".into());
            }
            let def = current_task(None)?;
            let out = task::start(&def).map_err(|e| format!("启动计划任务失败：{e}"))?;
            if !out.is_empty() {
                println!("{out}");
            }
            println!("已请求启动计划任务 {}。", def.name);
            Ok(())
        }
        ServiceMode::WinService => {
            let def = WindowsServiceDefinition::for_service("limefan-service.exe", Vec::new());
            let out = win_service::start(&def).map_err(|e| format!("启动 Windows 服务失败：{e}"))?;
            if !out.is_empty() {
                println!("{out}");
            }
            println!("已请求启动 Windows 服务 {}。", def.name);
            Ok(())
        }
        ServiceMode::Systemd => {
            let def = SystemdUnitDefinition::for_service("limefan-service", "hwmon", None);
            let out = systemd::start(&def).map_err(|e| format!("启动 systemd 服务失败：{e}"))?;
            if !out.is_empty() {
                println!("{out}");
            }
            println!("已启动 systemd 服务 {}。", def.unit_name);
            Ok(())
        }
        ServiceMode::Auto => unreachable!(),
    }
}

fn run_stop(mode: ServiceMode) -> AnyResult {
    match mode {
        ServiceMode::Task => {
            if !task::is_supported() {
                return Err("计划任务模式仅在 Windows 上可用；Linux 请使用 `--mode systemd`".into());
            }
            let def = current_task(None)?;
            let out = task::stop(&def).map_err(|e| format!("停止计划任务失败：{e}"))?;
            if !out.is_empty() {
                println!("{out}");
            }
            println!("已请求停止计划任务 {}。", def.name);
            Ok(())
        }
        ServiceMode::WinService => {
            let def = WindowsServiceDefinition::for_service("limefan-service.exe", Vec::new());
            let out = win_service::stop(&def).map_err(|e| format!("停止 Windows 服务失败：{e}"))?;
            if !out.is_empty() {
                println!("{out}");
            }
            println!("已请求停止 Windows 服务 {}。", def.name);
            Ok(())
        }
        ServiceMode::Systemd => {
            let def = SystemdUnitDefinition::for_service("limefan-service", "hwmon", None);
            let out = systemd::stop(&def).map_err(|e| format!("停止 systemd 服务失败：{e}"))?;
            if !out.is_empty() {
                println!("{out}");
            }
            println!("已停止 systemd 服务 {}。", def.unit_name);
            Ok(())
        }
        ServiceMode::Auto => unreachable!(),
    }
}

fn current_task(executable: Option<PathBuf>) -> Result<TaskDefinition, Box<dyn std::error::Error>> {
    let exe = resolve_executable(executable)?;
    Ok(TaskDefinition::for_service(exe, vec!["--daemon".to_string()]))
}

fn current_win_service(
    executable: Option<PathBuf>,
    backend: Option<String>,
    config_dir: Option<PathBuf>,
) -> Result<WindowsServiceDefinition, Box<dyn std::error::Error>> {
    let exe = resolve_executable(executable)?;
    let mut extra = Vec::new();
    if let Some(b) = backend {
        extra.push("--backend".to_string());
        extra.push(b);
    }
    if let Some(dir) = config_dir {
        extra.push("--config-dir".to_string());
        extra.push(dir.display().to_string());
    }
    Ok(WindowsServiceDefinition::for_service(exe, extra))
}

fn current_systemd(
    executable: Option<PathBuf>,
    backend: Option<String>,
    config_dir: Option<PathBuf>,
    udev_group: Option<String>,
) -> Result<SystemdUnitDefinition, Box<dyn std::error::Error>> {
    let exe = resolve_executable(executable)?;
    let mut def =
        SystemdUnitDefinition::for_service(exe, backend.unwrap_or_else(|| "hwmon".to_string()), config_dir);
    def.udev_group = udev_group;
    Ok(def)
}
