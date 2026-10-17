// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 的 LibreHardwareMonitor 后端。
//!
//! 它是 [`limefan_engine::hardware::Hardware`] 的一个实现，通过命名管道与一个
//! 独立进程 `lhm-sidecar.exe`（.NET，LHM 的忠实镜像）通信。
//!
//! # 为什么是独立进程，而不是链接进本进程
//!
//! 完整论证见 [`docs/adr/0001-lhm-integration.md`]。三句话版本：
//!
//! 1. **构建**：静态链接 LHM 需要 .NET SDK + NativeAOT，我们的 Linux `test`/`clippy`
//!    与 `cargo check --target x86_64-pc-windows-gnu` 三个 CI job 会一起挂掉；
//! 2. **权限**：链接进本进程意味着"谁链接谁提权"，与「非提权 UI + 特权服务」的
//!    架构直接冲突；
//! 3. **可测**：独立进程 + 纯管道客户端意味着整套协议和这一层语义都能在 Linux 上
//!    用 [`limefan_ipc::FakeSidecar`] 端到端验证，不需要 Windows。
//!
//! # 分工
//!
//! * sidecar（C#）：枚举 LHM 的传感器、读值、写值、交还固件。**不做任何判断**。
//! * 这里（Rust）：哪些算温度源、哪些控制点可写、哪个控制点配对哪个转速传感器
//!   （见 [`inventory`]），以及失败重连策略。

#![forbid(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod hardware;
pub mod inventory;
pub mod process;

pub use hardware::{BackendError, CONNECT_ATTEMPTS, CONNECT_DELAY, LhmHardware, RECONNECT_ATTEMPTS};
pub use inventory::{Inventory, build_inventory, paired_fan_id, sensor_kind};
pub use process::{
    EXECUTABLE_ENV, EXECUTABLE_NAME, SidecarProcess, StartError, connect_existing, discover_executable,
    missing_executable_hint,
};

pub use limefan_ipc::DEFAULT_TIMEOUT;
