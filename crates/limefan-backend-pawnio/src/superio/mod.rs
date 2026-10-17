// SPDX-License-Identifier: GPL-3.0-or-later
//! Super I/O 芯片层：LPC 访问、芯片识别、各家驱动。
//!
//! # 分层
//!
//! ```text
//!   nct67xx         Nuvoton NCT67xx 家族的寄存器语义        ← 纯逻辑，全部可测
//!         │
//!   lpc             LPC 配置空间：进/出配置模式、选 LDN、找 BAR、分 bank 读写
//!         │
//!   isa             ISA 总线互斥体（和别的监控软件抢寄存器用）
//!         │
//!   bus::RegisterBus  端口 I/O（真机 = PawnIO 的 LpcIO 模块；测试 = MockBus/fixture）
//! ```
//!
//! # 硬件事实从哪来
//!
//! 这一层写的全是**寄存器地址与位含义**这类硬件事实。来源：
//!
//! * PawnIO `LpcIO` 模块源码（LGPL-2.1）—— 端口 I/O 原语与 BAR 发现规则；
//! * 公开数据手册；
//! * LibreHardwareMonitor 的芯片表（MPL-2.0）—— **只当规格参考读**，不复制代码；
//!   凡是照它写的常量都在注释里标了出处。
//!
//! # 为什么能测
//!
//! 除了 [`bus::pawnio`] 那一层，全部逻辑只依赖 [`RegisterBus`]。于是：
//!
//! * 芯片识别、bank 切换、温度解码、PWM 写入的**全部分支**都能在 Linux 上跑；
//! * 真机录下来的对话可以回放（[`crate::bus::fixture`]），成为回归资产；
//! * "寄存器读回 0xFF"、"基址只从备用地址对暴露"这些真机难复现的路径可以手工构造。

pub mod chip;
pub mod isa;
pub mod lpc;
pub mod nct67xx;
pub mod tables;

pub use chip::{Chip, ChipFamily, Identified};
pub use isa::IsaBusLock;
pub use lpc::{Lpc, LpcError};
pub use nct67xx::{Nct67xx, Nct67xxError};
