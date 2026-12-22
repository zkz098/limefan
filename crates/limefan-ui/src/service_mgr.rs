// SPDX-License-Identifier: GPL-3.0-or-later
//! GUI 侧的引擎服务安装、启动与卸载（保持 UI 进程自身非提权）。
//!
//! * Windows：通过 PowerShell `Start-Process -Verb RunAs -Wait -PassThru` 触发标准 UAC 弹窗，
//!   以管理员权限运行同目录的 `limefan.exe service install --start / start / uninstall`；
//! * Linux：优先通过 `pkexec` 提权运行同目录的 `limefan service ... --mode systemd`，
//!   系统未安装 `pkexec` 时给出明确的 `sudo` 命令提示。

use std::path::{Path, PathBuf};
use std::process::Command;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::bridge::{Bridge, UiCommand};
use crate::ui::{MainWindow, Notice};

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 服务操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceAction {
    InstallAndStart,
    Start,
    Uninstall,
}

impl ServiceAction {
    fn cli_args(self) -> &'static [&'static str] {
        match self {
            Self::InstallAndStart => {
                if cfg!(target_os = "linux") {
                    &["service", "install", "--mode", "systemd"]
                } else {
                    &["service", "install", "--start"]
                }
            }
            Self::Start => {
                if cfg!(target_os = "linux") {
                    &["service", "start", "--mode", "systemd"]
                } else {
                    &["service", "start"]
                }
            }
            Self::Uninstall => {
                if cfg!(target_os = "linux") {
                    &["service", "uninstall", "--mode", "systemd"]
                } else {
                    &["service", "uninstall"]
                }
            }
        }
    }

    fn success_message(self) -> &'static str {
        match self {
            Self::InstallAndStart => "已安装开机自启服务并请求启动引擎，正在等待连接…",
            Self::Start => "已请求启动特权引擎服务，正在等待连接…",
            Self::Uninstall => "已卸载开机自启服务。",
        }
    }
}

/// 绑定主窗口上的服务安装 / 启动 / 卸载回调，并在启动时异步探测安装状态。
pub fn wire_service_callbacks(window: &MainWindow, bridge: &Bridge) {
    refresh_installed_state(window);
    wire_one_action(window, bridge, ServiceAction::InstallAndStart);
    wire_one_action(window, bridge, ServiceAction::Start);
    wire_one_action(window, bridge, ServiceAction::Uninstall);
}

/// 异步探测服务是否已安装并更新到窗口属性。
pub fn refresh_installed_state(window: &MainWindow) {
    let weak = window.as_weak();
    std::thread::spawn(move || {
        let installed = is_service_installed();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(win) = weak.upgrade() {
                win.set_service_installed(installed);
            }
        });
    });
}

fn wire_one_action(window: &MainWindow, bridge: &Bridge, action: ServiceAction) {
    let weak = window.as_weak();
    let bridge = bridge.clone();
    let handler = move || {
        let Some(win) = weak.upgrade() else {
            return;
        };
        if win.get_service_busy() {
            return;
        }
        win.set_service_busy(true);
        let weak_done = weak.clone();
        let bridge = bridge.clone();
        std::thread::spawn(move || {
            let outcome = run_elevated_cli(action.cli_args());
            let installed = is_service_installed();
            if outcome.is_ok() {
                bridge.send(UiCommand::Refresh);
            }
            let _ = slint::invoke_from_event_loop(move || {
                let Some(win) = weak_done.upgrade() else {
                    return;
                };
                win.set_service_busy(false);
                win.set_service_installed(installed);
                let notice = match outcome {
                    Ok(()) => Notice { text: action.success_message().into(), tone: "info".into() },
                    Err(err) => Notice { text: err.into(), tone: "danger".into() },
                };
                win.set_notices(ModelRc::new(VecModel::from(vec![notice])));
            });
        });
    };

    match action {
        ServiceAction::InstallAndStart => window.on_install_service_requested(handler),
        ServiceAction::Start => window.on_start_service_requested(handler),
        ServiceAction::Uninstall => window.on_uninstall_service_requested(handler),
    }
}

/// 检测本机是否已安装开机自启服务（无需管理员权限）。
#[must_use]
pub fn is_service_installed() -> bool {
    #[cfg(target_os = "windows")]
    {
        if hidden_command("schtasks")
            .args(["/Query", "/TN", "LimeFan", "/FO", "LIST"])
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return true;
        }
        hidden_command("sc").args(["query", "LimeFan"]).output().is_ok_and(|o| o.status.success())
    }

    #[cfg(target_os = "linux")]
    {
        Path::new("/etc/systemd/system/limefan.service").is_file()
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        false
    }
}

/// 查找与 `limefan-ui` 同目录的 `limefan` CLI 可执行文件。
pub fn discover_cli_executable() -> Result<PathBuf, String> {
    let mut dir = std::env::current_exe().map_err(|e| format!("无法获取当前程序路径：{e}"))?;
    dir.pop();
    let mut cli = dir.join("limefan");
    if cfg!(windows) {
        cli.set_extension("exe");
    }
    if !cli.is_file() {
        return Err(format!("找不到同目录的 {}，无法从界面执行服务管理命令。", cli.display()));
    }
    Ok(cli)
}

/// 构造 Windows PowerShell `Start-Process -Verb RunAs` 提权脚本。
///
/// 使用单引号转义路径与参数，避免空格与特殊字符注入；并等待子进程结束以透传真实退出码。
#[must_use]
pub fn build_powershell_runas_script(cli_path: &Path, args: &[&str]) -> String {
    let escaped_exe = ps_single_quote(&cli_path.to_string_lossy());
    let escaped_args = args.iter().map(|a| ps_single_quote(a)).collect::<Vec<_>>().join(", ");
    format!(
        "$p = Start-Process -FilePath {escaped_exe} -ArgumentList @({escaped_args}) -Verb RunAs -WindowStyle Hidden -Wait -PassThru; exit $p.ExitCode"
    )
}

fn ps_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn run_elevated_cli(args: &[&str]) -> Result<(), String> {
    let cli = discover_cli_executable()?;

    #[cfg(target_os = "windows")]
    {
        let script = build_powershell_runas_script(&cli, args);
        let output = hidden_command("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
            .output()
            .map_err(|e| format!("无法启动 PowerShell 进行管理员授权：{e}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("canceled") || stderr.contains("cancelled") || stderr.contains("取消") {
            return Err("已取消管理员权限授权。".into());
        }
        let detail = stderr.trim();
        if detail.is_empty() {
            Err(format!("服务管理命令执行失败（退出码 {:?}）。", output.status.code()))
        } else {
            Err(format!("服务管理命令执行失败：{detail}"))
        }
    }

    #[cfg(target_os = "linux")]
    {
        let output = Command::new("pkexec").arg(&cli).args(args).output();
        match output {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                if out.status.code() == Some(126) || stderr.contains("dismissed") {
                    return Err("已取消管理员权限授权。".into());
                }
                Err(format!("服务管理命令执行失败：{}", stderr.trim()))
            }
            Err(_) => Err(format!(
                "当前系统未安装 pkexec，请在终端运行：`sudo {} {}`",
                cli.display(),
                args.join(" ")
            )),
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (cli, args);
        Err("当前平台暂不支持从界面安装系统服务。".into())
    }
}

#[cfg(target_os = "windows")]
fn hidden_command(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_script_escapes_spaces_and_single_quotes() {
        let path = Path::new(r"C:\Program Files\O'Brien\limefan.exe");
        let script = build_powershell_runas_script(path, &["service", "install", "--start"]);
        assert!(script.contains(r"'C:\Program Files\O''Brien\limefan.exe'"), "{script}");
        assert!(script.contains("@('service', 'install', '--start')"), "{script}");
        assert!(script.contains("-Verb RunAs -WindowStyle Hidden -Wait -PassThru"));
    }

    #[test]
    fn service_actions_produce_expected_cli_args() {
        let install = ServiceAction::InstallAndStart.cli_args();
        assert_eq!(install[0], "service");
        assert_eq!(install[1], "install");
        let uninstall = ServiceAction::Uninstall.cli_args();
        assert_eq!(uninstall[0], "service");
        assert_eq!(uninstall[1], "uninstall");
    }
}
