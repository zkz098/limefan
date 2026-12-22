// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux 后端的服务化配套（systemd unit、udev 权限规则、sd_notify 协议）。
//!
//! * 单元文件与 udev 规则生成均为纯函数，跨平台可测；
//! * `notify_ready` / `notify_stopping` 直接向 `$NOTIFY_SOCKET` 发 Unix 数据报，
//!   零额外依赖，非 systemd 环境下静默跳过。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// 默认 systemd 服务单元名。
pub const UNIT_NAME: &str = "limefan.service";
/// 默认系统级 systemd 单元路径。
pub const SYSTEM_UNIT_PATH: &str = "/etc/systemd/system/limefan.service";
/// 默认 udev 规则路径。
pub const UDEV_RULES_PATH: &str = "/etc/udev/rules.d/99-limefan-hwmon.rules";
/// 默认服务配置目录（Linux 系统级服务）。
pub const DEFAULT_CONFIG_DIR: &str = "/etc/limefan";

/// systemd 单元配置定义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdUnitDefinition {
    pub unit_name: String,
    pub unit_path: PathBuf,
    pub executable: PathBuf,
    pub backend: String,
    pub config_dir: Option<PathBuf>,
    pub udev_group: Option<String>,
}

impl SystemdUnitDefinition {
    /// 构造面向 Linux hwmon 的默认 systemd 服务定义。
    #[must_use]
    pub fn for_service(
        executable: impl Into<PathBuf>,
        backend: impl Into<String>,
        config_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            unit_name: UNIT_NAME.to_string(),
            unit_path: PathBuf::from(SYSTEM_UNIT_PATH),
            executable: executable.into(),
            backend: backend.into(),
            config_dir: config_dir.or_else(|| Some(PathBuf::from(DEFAULT_CONFIG_DIR))),
            udev_group: None,
        }
    }

    /// 构造 `ExecStart=` 命令行。
    #[must_use]
    pub fn exec_start(&self) -> String {
        let mut cmd = format!("{} --daemon --backend {}", self.executable.display(), self.backend);
        if let Some(dir) = &self.config_dir {
            cmd.push_str(&format!(" --config-dir {}", dir.display()));
        }
        cmd
    }

    /// 渲染完整的 `limefan.service` 单元内容。
    #[must_use]
    pub fn render_unit(&self) -> String {
        let exec = self.exec_start();
        let rw_config = self.config_dir.as_ref().map(|d| format!(" {}", d.display())).unwrap_or_default();
        format!(
            "[Unit]\n\
             Description=LimeFan Hardware Fan Control Service\n\
             After=local-fs.target systemd-udevd.service\n\
             \n\
             [Service]\n\
             Type=notify\n\
             ExecStart={exec}\n\
             Restart=on-failure\n\
             RestartSec=5\n\
             TimeoutStopSec=15\n\
             KillSignal=SIGTERM\n\
             ProtectSystem=strict\n\
             ProtectHome=read-only\n\
             ReadWritePaths=/sys/class/hwmon /sys/devices /run{rw_config}\n\
             NoNewPrivileges=yes\n\
             \n\
             [Install]\n\
             WantedBy=multi-user.target\n"
        )
    }

    /// 渲染可选的 hwmon PWM 写权限 udev 规则（便于指定用户组免 root 访问）。
    #[must_use]
    pub fn render_udev_rules(group: &str) -> String {
        format!(
            "# SPDX-License-Identifier: GPL-3.0-or-later\n\
             # Allow group `{group}` to control Linux hwmon PWM fan channels.\n\
             SUBSYSTEM==\"hwmon\", ACTION==\"add|change\", RUN+=\"/bin/sh -c 'chgrp -R {group} /sys$devpath/pwm* 2>/dev/null || true; chmod -R g+rw /sys$devpath/pwm* 2>/dev/null || true'\"\n"
        )
    }

    /// 供状态打印的一行描述。
    #[must_use]
    pub fn describe(&self) -> String {
        format!("{} ({}) → {}", self.unit_name, self.unit_path.display(), self.exec_start())
    }
}

/// 当前平台是否支持 Linux systemd 服务化。
#[must_use]
pub const fn is_supported() -> bool {
    cfg!(target_os = "linux")
}

/// 安装 systemd 单元（及可选 udev 规则），并执行 `daemon-reload` + `enable --now`。
pub fn install(def: &SystemdUnitDefinition) -> Result<String, String> {
    if let Some(dir) = &def.config_dir {
        fs::create_dir_all(dir).map_err(|e| format!("无法创建配置目录 {}：{e}", dir.display()))?;
    }
    if let Some(parent) = def.unit_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("无法创建单元目录 {}：{e}", parent.display()))?;
    }
    fs::write(&def.unit_path, def.render_unit())
        .map_err(|e| format!("无法写入 {}：{e}（通常需要 sudo / root 权限）", def.unit_path.display()))?;

    if let Some(group) = &def.udev_group {
        let udev_path = Path::new(UDEV_RULES_PATH);
        fs::write(udev_path, SystemdUnitDefinition::render_udev_rules(group))
            .map_err(|e| format!("无法写入 {}：{e}", udev_path.display()))?;
        let _ = run_cmd("udevadm", &["control", "--reload-rules"]);
        let _ = run_cmd("udevadm", &["trigger", "--subsystem-match=hwmon"]);
    }

    run_cmd("systemctl", &["daemon-reload"])?;
    run_cmd("systemctl", &["enable", "--now", &def.unit_name])
}

/// 停止、禁用并移除 systemd 单元（以及若存在的 udev 规则）。
pub fn uninstall(def: &SystemdUnitDefinition) -> Result<String, String> {
    let _ = run_cmd("systemctl", &["disable", "--now", &def.unit_name]);
    if def.unit_path.exists() {
        fs::remove_file(&def.unit_path).map_err(|e| format!("无法删除 {}：{e}", def.unit_path.display()))?;
    }
    let udev_path = Path::new(UDEV_RULES_PATH);
    if udev_path.exists() {
        let _ = fs::remove_file(udev_path);
        let _ = run_cmd("udevadm", &["control", "--reload-rules"]);
    }
    run_cmd("systemctl", &["daemon-reload"])
}

/// 启动 systemd 服务。
pub fn start(def: &SystemdUnitDefinition) -> Result<String, String> {
    run_cmd("systemctl", &["start", &def.unit_name])
}

/// 停止 systemd 服务。
pub fn stop(def: &SystemdUnitDefinition) -> Result<String, String> {
    run_cmd("systemctl", &["stop", &def.unit_name])
}

/// 检查 systemd 单元文件是否已安装。
#[must_use]
pub fn is_installed(def: &SystemdUnitDefinition) -> bool {
    def.unit_path.is_file()
}

fn run_cmd(program: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(program).args(args).output().map_err(|e| format!("无法执行 {program}：{e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(stdout)
    } else {
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(if detail.is_empty() {
            format!("{program} 退出码 {:?}", output.status.code())
        } else {
            detail
        })
    }
}

/// 通知 systemd 服务已就绪（`READY=1`）。非 systemd 环境静默忽略。
pub fn notify_ready() {
    send_sd_notify("READY=1");
}

/// 通知 systemd 服务正在停止（`STOPPING=1`）。
pub fn notify_stopping() {
    send_sd_notify("STOPPING=1");
}

#[cfg(unix)]
fn send_sd_notify(payload: &str) {
    use std::os::unix::net::UnixDatagram;

    let Some(socket_path) = std::env::var_os("NOTIFY_SOCKET") else {
        return;
    };
    let path_str = socket_path.to_string_lossy();
    if path_str.is_empty() || path_str.starts_with('@') {
        return;
    }
    if let Ok(sock) = UnixDatagram::unbound() {
        let _ = sock.send_to(payload.as_bytes(), Path::new(&socket_path));
    }
}

#[cfg(not(unix))]
fn send_sd_notify(_payload: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_systemd_unit_and_udev_rules() {
        let def = SystemdUnitDefinition::for_service(
            "/usr/local/bin/limefan-service",
            "hwmon",
            Some(PathBuf::from("/etc/limefan")),
        );
        let unit = def.render_unit();
        assert!(unit.contains("Type=notify"));
        assert!(unit.contains(
            "ExecStart=/usr/local/bin/limefan-service --daemon --backend hwmon --config-dir /etc/limefan"
        ));
        assert!(unit.contains("ReadWritePaths=/sys/class/hwmon /sys/devices /run /etc/limefan"));
        assert!(unit.contains("WantedBy=multi-user.target"));

        let udev = SystemdUnitDefinition::render_udev_rules("limefan");
        assert!(udev.contains("SUBSYSTEM==\"hwmon\""));
        assert!(udev.contains("chgrp -R limefan"));
    }
}
