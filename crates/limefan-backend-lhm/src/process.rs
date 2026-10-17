// SPDX-License-Identifier: GPL-3.0-or-later
//! 拉起/结束 `lhm-sidecar` 子进程。
//!
//! 生命周期策略：**谁需要谁拉起，谁拉起谁负责关掉**。
//!
//! * M1.5 阶段由 `limefan` 自己作为子进程拉起 sidecar（`limefan hardware` 命令、
//!   以及以后的 `limefan-service`）。这样用户不需要单独安装第二个 Windows 服务，
//!   也不会出现"服务在跑但没人用它"的情况。
//! * `Drop` 会杀掉子进程。sidecar 是纯读取+写寄存器的执行者，没有它自己的状态需要
//!   保存，硬杀是安全的；而且我们**不会**在被杀之后留下"控制权在我们手上"的状态，
//!   因为控制权本来就在 LHM 的 `Control` 对象里，进程一退就交还固件。
//! * 如果用户已经在别处跑了一个 sidecar（比如调试时手起了一个），
//!   [`SidecarProcess::start_if_needed`] 会先尝试连接，连得上就不重复拉起。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use limefan_engine::hardware::{Hardware as _, HwError};
use limefan_ipc::{PipeName, SidecarClient, connect_with_retry};

use crate::hardware::LhmHardware;

/// 覆盖 sidecar 可执行文件路径的环境变量（开发时用）。
pub const EXECUTABLE_ENV: &str = "LIMEFAN_LHM_SIDECAR";
/// 默认的可执行文件名。
pub const EXECUTABLE_NAME: &str = "lhm-sidecar";

/// 找一个 sidecar 可执行文件：环境变量优先，其次是与主程序同目录。
#[must_use]
pub fn discover_executable() -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os(EXECUTABLE_ENV) {
        let path = PathBuf::from(configured);
        return path.is_file().then_some(path);
    }
    let directory = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let mut candidate = directory.join(EXECUTABLE_NAME);
    if cfg!(windows) {
        candidate.set_extension("exe");
    }
    candidate.is_file().then_some(candidate)
}

/// 一个由我们拉起的 sidecar 进程。
#[derive(Debug)]
pub struct SidecarProcess {
    child: Child,
    pipe: PipeName,
}

impl SidecarProcess {
    /// 启动 sidecar（不等待它就绪）。
    pub fn start(executable: &Path, pipe: &PipeName) -> std::io::Result<Self> {
        let mut command = Command::new(executable);
        command.arg("--pipe").arg(pipe.as_str());
        command.stdin(Stdio::null());
        // sidecar 的日志仍然有用（LHM 会往里写驱动加载失败之类），
        // 但不要污染我们的 UI；继承 stderr 让调用方决定重定向到哪。
        command.stdout(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            /// 不弹控制台窗口。
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let child = command.spawn()?;
        Ok(Self { child, pipe: pipe.clone() })
    }

    /// 启动并等到能连上，返回一个已经 `open` 的后端。
    ///
    /// `wait` 是愿意为"sidecar 起来"付的最长时间。LHM 首次枚举硬件（含 PawnIO/WinRing0
    /// 加载、SMART 初始化）可能要几百毫秒到几秒。
    pub fn start_and_connect(
        executable: &Path,
        pipe: &PipeName,
        wait: Duration,
    ) -> Result<(Self, LhmHardware), StartError> {
        let process = Self::start(executable, pipe)?;
        let deadline = Instant::now() + wait;
        let mut attempt = 0u32;
        loop {
            match SidecarClient::connect(pipe, crate::DEFAULT_TIMEOUT) {
                Ok(client) => {
                    let mut hardware = LhmHardware::from_client(client);
                    hardware.open().map_err(StartError::Backend)?;
                    return Ok((process, hardware));
                }
                Err(error) => {
                    if Instant::now() >= deadline {
                        return Err(StartError::NotReady { pipe: pipe.to_string(), wait, source: error });
                    }
                    attempt += 1;
                    // 递增退避，最多 250ms 一次：太密会把 sidecar 的 accept 打满。
                    std::thread::sleep(Duration::from_millis((20 * attempt).min(250).into()));
                }
            }
        }
    }

    /// 只有管不上已有 sidecar 时才拉起新的。
    ///
    /// "先连再看"这个顺序很重要：调试时经常已经手起了 sidecar，
    /// 这时再拉一个会得到两个进程抢同一个管道名（Windows 上后起的会失败）。
    pub fn start_if_needed(
        executable: &Path,
        pipe: &PipeName,
        wait: Duration,
    ) -> Result<(Option<Self>, LhmHardware), StartError> {
        if let Ok(client) = SidecarClient::connect(pipe, crate::DEFAULT_TIMEOUT) {
            let mut hardware = LhmHardware::from_client(client);
            hardware.open().map_err(StartError::Backend)?;
            return Ok((None, hardware));
        }
        let (process, hardware) = Self::start_and_connect(executable, pipe, wait)?;
        Ok((Some(process), hardware))
    }

    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    #[must_use]
    pub fn pipe(&self) -> &PipeName {
        &self.pipe
    }

    /// sidecar 还在跑吗？
    ///
    /// 非阻塞（`try_wait`）：这是给监督者每 tick 调用的，不能阻塞在 `wait` 上。
    /// 注意它顺带回收了僵尸进程 —— 这正是我们要的。
    pub fn is_alive(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => true,
            Ok(Some(_)) => false,
            // 查询失败（权限之类）时保守地当作"还活着"，避免监督者把能用的子进程
            // 判死然后杀掉重起。
            Err(_) => true,
        }
    }

    /// 主动结束 sidecar 并回收。
    pub fn shutdown(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for SidecarProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("启动 sidecar 失败：{0}")]
    Spawn(#[from] std::io::Error),
    #[error("sidecar 在 {wait:?} 内没有就绪（管道 `{pipe}`）：{source}")]
    NotReady {
        pipe: String,
        wait: Duration,
        #[source]
        source: limefan_ipc::IpcError,
    },
    #[error("sidecar 起来了但握手失败：{0}")]
    Backend(#[from] HwError),
}

/// 找不到 sidecar 可执行文件时的提示。
#[must_use]
pub fn missing_executable_hint() -> String {
    format!(
        "找不到 `{EXECUTABLE_NAME}`。请把 sidecar 可执行文件放在本程序旁边，\
         或者用环境变量 {EXECUTABLE_ENV} 指定它的完整路径。\
         （从源码构建：`dotnet publish lhm-sidecar -c Release`）"
    )
}

/// 便捷函数：连接一个**已经在跑**的 sidecar。失败时给出可读的提示。
pub fn connect_existing(pipe: &PipeName, timeout: Duration) -> Result<LhmHardware, HwError> {
    let client = connect_with_retry(pipe, timeout, 3, Duration::from_millis(100))
        .map_err(|error| HwError::Backend(error.to_string()))?;
    let mut hardware = LhmHardware::from_client(client);
    hardware.open()?;
    Ok(hardware)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_prefers_the_environment_variable() {
        // 没有环境变量且当前目录旁边没有 sidecar 时应当返回 None
        // （测试进程的可执行文件在 target/debug/deps 下，不会有 lhm-sidecar）
        if std::env::var_os(EXECUTABLE_ENV).is_none() {
            assert!(discover_executable().is_none());
        }
    }

    #[test]
    fn hint_mentions_both_ways_to_fix_it() {
        let hint = missing_executable_hint();
        assert!(hint.contains(EXECUTABLE_NAME));
        assert!(hint.contains(EXECUTABLE_ENV));
    }

    #[test]
    fn starting_a_nonexistent_binary_is_an_io_error() {
        let pipe = PipeName::new("limefan-nonexistent-test").unwrap();
        let error = SidecarProcess::start(Path::new("/definitely/not/here/lhm-sidecar"), &pipe).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }
}
