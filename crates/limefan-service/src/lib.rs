// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 守护进程。
//!
//! 三块：
//!
//! * [`daemon`] —— 控制线程 + 控制面服务端 + 收摊顺序；
//! * [`supervisor`] —— sidecar 子进程监督（退避、上限、恢复）；
//! * [`log`] —— 无窗口进程的滚动日志；
//! * [`signal`] —— Ctrl+C / SIGTERM → 干净的收摊路径；
//! * [`watchdog`] —— 引擎被**硬杀**时交还固件（唯一挡不住 `TerminateProcess` 的那条路）；
//! * [`task`] —— 开机自启（计划任务，而不是 Windows 服务）。
//!
//! 刻意不认识任何具体后端：`daemon::Service` 只拿一个建好的
//! [`limefan_engine::Engine`] 和一个可选的监督者。于是"服务化"的全部逻辑都能在
//! Linux 上用 `MockHardware` 跑测试。

#![deny(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod daemon;
pub mod log;
pub mod rules_watcher;
pub mod signal;
pub mod supervisor;
pub mod systemd;
pub mod task;
pub mod watchdog;
pub mod win_service;

pub use daemon::{DEFAULT_TICK, Service, ServiceOptions};
pub use log::{Level, LogFile, Logger, format_timestamp};
pub use supervisor::{ChildProcess, RestartPolicy, SpawnFn, Supervisor, SupervisorEvent, SupervisorState};
pub use systemd::SystemdUnitDefinition;
pub use task::{TaskDefinition, format_delay, install, is_installed, is_supported, uninstall};
pub use watchdog::{Watchdog, WatchdogExit};
pub use win_service::WindowsServiceDefinition;
