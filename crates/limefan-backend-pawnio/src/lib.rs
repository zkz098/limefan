// SPDX-License-Identifier: GPL-3.0-or-later
//! 纯 Rust 的硬件后端：直接通过 PawnIO 访问 Super I/O，不依赖 .NET。
//!
//! # 这一层解决什么
//!
//! M1.5 的 LHM 后端能工作，但它把"支持哪些芯片"这件事交给了上游：
//! 新芯片要等 LibreHardwareMonitor 发版，出问题也只能等上游修。而且它带来第二条
//! 语言栈（.NET，72 MB 的 sidecar）。
//!
//! 这个 crate 自己读 Super I/O。做法是把问题**分层**，让最容易出错的部分变得可测：
//!
//! ```text
//!   superio::nct67xx      芯片语义：探测、bank 切换、读温度、写 PWM   ← 纯逻辑，Linux 可测
//!         │
//!   bus::RegisterBus      寄存器访问的抽象                       ← 接口
//!         ├── bus::mock       内存寄存器映射                    ← Linux 可测
//!         ├── bus::fixture    回放真机录下来的对话               ← Linux 可测
//!         └── bus::pawnio     真机：PawnIO 的 LpcIO 模块         ← 只有这一层需要硬件
//!               │
//!         pawnio::ffi        PawnIOLib.dll 的 5 个导出
//! ```
//!
//! 关键收益：**芯片驱动的全部逻辑都能在 Linux 上跑测试**，包括"寄存器读回 0xFF"
//! 这类真机上几乎复现不了的路径；而真机那一层（`bus::pawnio`）的契约
//! （哪个 ioctl、in/out 各几个条目）被测试逐条锁住。
//!
//! # 为什么用 PawnIO 而不是 WinRing0
//!
//! WinRing0 已被微软 Defender 标记为易受攻击的驱动。PawnIO 是它的现代替代：
//! 内核驱动签名、可审计、按需加载模块而不是暴露任意寄存器。我们的 `deny.toml`
//! 永久禁止 WinRing0。
//!
//! # 与 LHM 后端的关系
//!
//! 两者都实现 [`limefan_engine::hardware::Hardware`]，可以同时存在、按芯片选择，
//! 也可以互相校验（`docs/m2-plan.md` 的 §2.5 对等性验收）。自研后端出问题时
//! `--backend auto` 始终能退回 LHM。

#![deny(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod bus;
pub mod hardware;
pub mod pawnio;
pub mod superio;

pub use bus::{BusError, BusOp, RegisterBus};
pub use hardware::PawnioHardware;
pub use pawnio::error::{PawnIoDevice, PawnIoError, Status};
pub use pawnio::ffi::{FakePawnIo, LibloadingApi, PawnIoApi};
pub use pawnio::modules::{self, ModuleBlob};
pub use superio::{Chip, ChipFamily, Identified, Lpc, Nct67xx};
