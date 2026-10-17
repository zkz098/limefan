// SPDX-License-Identifier: GPL-3.0-or-later
//! 寄存器总线：芯片驱动只认这一层。
//!
//! # 为什么要抽这一层
//!
//! 芯片驱动（探测型号、切 bank、读温度、写 PWM）是本项目里**最容易出错**的部分：
//! 一个位写错就是风扇乱转。而它出错时最难的地方是**没法测** —— 真机上你只有一台
//! 主板、一个固件版本，而且"寄存器读回 0xFF"这种路径几乎复现不了。
//!
//! 把"访问寄存器"抽成 trait 之后，芯片逻辑就变成纯函数式的转换：
//! `(寄存器读到的值) → (要写的寄存器)`。于是它能在 Linux 上跑，
//! 能用 fixture 回放真机录下来的对话，也能构造真机上遇不到的病态输入。
//!
//! # 三个实现
//!
//! * [`pawnio::PawnIoBus`] —— 真机：通过 PawnIO 的 `LpcIO` 模块做端口 I/O；
//! * [`mock::MockBus`] —— 内存里的寄存器映射，用来写芯片测试；
//! * [`fixture::ReplayBus`] —— 按真机录下来的对话逐条应答（回归测试的核心资产）。
//!
//! 外加 [`fixture::Recorder`]：包住任意总线，把对话录成 fixture。

pub mod fixture;
pub mod mock;
pub mod pawnio;

use std::fmt::Debug;

/// 一次总线访问（含读到的值）。
///
/// 这是 fixture 的**唯一**格式：录制、回放、断言都用它。刻意带上读到的值 ——
/// 只记"读过 0x20"而丢掉"读到 0xD4"的话，回放就无法复现真机的行为。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
pub enum BusOp {
    SelectSlot { slot: u8 },
    FindBars,
    SuperioInb { reg: u8, value: u8 },
    SuperioInw { reg: u8, value: u16 },
    SuperioOutb { reg: u8, value: u8 },
    PioInb { port: u16, value: u8 },
    PioOutb { port: u16, value: u8 },
}

impl BusOp {
    /// 人类可读的一行（诊断 / 断言失败时的对比）。
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::SelectSlot { slot } => format!("select_slot({slot})"),
            Self::FindBars => "find_bars()".to_string(),
            Self::SuperioInb { reg, value } => format!("superio_inb({reg:#04X}) -> {value:#04X}"),
            Self::SuperioInw { reg, value } => format!("superio_inw({reg:#04X}) -> {value:#06X}"),
            Self::SuperioOutb { reg, value } => format!("superio_outb({reg:#04X}, {value:#04X})"),
            Self::PioInb { port, value } => format!("pio_inb({port:#06X}) -> {value:#04X}"),
            Self::PioOutb { port, value } => format!("pio_outb({port:#06X}, {value:#04X})"),
        }
    }

    /// 这是一次读吗？（回放时只有读需要比对值。）
    #[must_use]
    pub const fn is_read(&self) -> bool {
        matches!(self, Self::SuperioInb { .. } | Self::SuperioInw { .. } | Self::PioInb { .. })
    }
}

/// 总线访问失败。
///
/// 刻意与 [`crate::pawnio::error::PawnIoError`] 分开：芯片驱动不该知道
/// "PawnIO" 这个词，否则回放和 mock 都没法用同一套错误类型。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BusError {
    /// 模块还没准备好（没选 slot / 没 find_bars）。
    ///
    /// 这**总是**驱动的 bug：正常的调用序列不会碰到它。
    #[error("总线还没准备好：{0}")]
    NotReady(String),

    /// 端口/寄存器被拒绝（真机上对应 `is_port_allowed` 的拒绝）。
    #[error("总线拒绝访问 {target}：{reason}")]
    AccessDenied { target: String, reason: String },

    /// 真机/驱动层面的失败。
    #[error("总线错误：{0}")]
    Driver(String),

    /// 回放时与录制不一致 —— 说明驱动逻辑变了，或 fixture 过时了。
    #[error("回放不一致：期望 {expected}，实际 {actual}")]
    Replay { expected: String, actual: String },

    /// mock 的配置问题（测试写错了）。
    #[error("mock 总线配置错误：{0}")]
    Mock(String),
}

/// 芯片驱动能做的全部事情。
///
/// 与 PawnIO 的 `LpcIO` 模块一一对应（见 `pawnio/pawnio.rs` 里的契约测试）：
/// 没有"读任意物理内存"、没有"读 MSR" —— 那些要另一个模块，也就意味着另一个 trait。
pub trait RegisterBus: Send + Debug {
    /// 选中芯片所在的 LPC 槽：0 = 0x2E/0x2F，1 = 0x4E/0x4F。
    ///
    /// 真机上这一步会重置模块状态，所以**之后必须重新 `find_bars`**。
    fn select_slot(&mut self, slot: u8) -> Result<(), BusError>;

    /// 发现 BAR，之后才能通过 [`Self::pio_inb`] 访问扩展寄存器。
    fn find_bars(&mut self) -> Result<(), BusError>;

    /// 读一个配置寄存器。
    fn superio_inb(&mut self, reg: u8) -> Result<u8, BusError>;

    /// 读一个 16 位的配置寄存器（大端：`(inb(reg) << 8) | inb(reg + 1)`）。
    fn superio_inw(&mut self, reg: u8) -> Result<u16, BusError>;

    /// 写一个配置寄存器。
    fn superio_outb(&mut self, reg: u8, value: u8) -> Result<(), BusError>;

    /// 从一个**已发现的 BAR** 里读字节。
    fn pio_inb(&mut self, port: u16) -> Result<u8, BusError>;

    /// 往一个**已发现的 BAR** 里写字节。
    fn pio_outb(&mut self, port: u16, value: u8) -> Result<(), BusError>;

    /// 访问日志 —— 如果这个实现记录的话（[`mock::MockBus`] 与
    /// [`fixture::Recorder`] 记录）。真机实现返回 `None`。
    ///
    /// 存在的理由：测试要断言"驱动到底往哪些端口写了什么"，而这正是芯片驱动
    /// 最容易错的地方。
    fn access_log(&self) -> Option<&[BusOp]> {
        None
    }
}

/// 便利方法：把连续几个寄存器读成一个字节数组。
pub fn read_block(bus: &mut dyn RegisterBus, reg: u8, count: u8) -> Result<Vec<u8>, BusError> {
    (0..count).map(|offset| bus.superio_inb(reg.wrapping_add(offset))).collect()
}

/// 便利方法：往一个 BAR 里的连续地址写一串字节。
pub fn write_block(bus: &mut dyn RegisterBus, port: u16, values: &[u8]) -> Result<(), BusError> {
    for (offset, value) in values.iter().enumerate() {
        bus.pio_outb(port.wrapping_add(offset as u16), *value)?;
    }
    Ok(())
}

/// 便利方法：从一个 BAR 里的连续地址读一串字节。
pub fn read_port_block(bus: &mut dyn RegisterBus, port: u16, count: usize) -> Result<Vec<u8>, BusError> {
    (0..count).map(|offset| bus.pio_inb(port.wrapping_add(offset as u16))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::mock::MockBus;

    #[test]
    fn operations_describe_themselves() {
        assert_eq!(BusOp::FindBars.describe(), "find_bars()");
        assert_eq!(BusOp::SuperioInb { reg: 0x20, value: 0xD4 }.describe(), "superio_inb(0x20) -> 0xD4");
        assert_eq!(BusOp::PioOutb { port: 0x0A01, value: 0xFF }.describe(), "pio_outb(0x0A01, 0xFF)");
        assert!(BusOp::PioInb { port: 1, value: 2 }.is_read());
        assert!(!BusOp::PioOutb { port: 1, value: 2 }.is_read());
    }

    #[test]
    fn block_helpers_read_and_write_in_order() {
        let mut bus = MockBus::new();
        bus.add_chip(0, 0xD4, 0x51);
        bus.add_bar(0, 0x0B, 0x1000);
        bus.select_slot(0).unwrap();
        bus.find_bars().unwrap();
        bus.set_port(0x1000, 1);
        bus.set_port(0x1001, 2);
        bus.set_port(0x1002, 3);
        assert_eq!(read_port_block(&mut bus, 0x1000, 3).unwrap(), vec![1, 2, 3]);

        write_block(&mut bus, 0x1000, &[9, 8]).unwrap();
        assert_eq!(bus.port(0x1000), Some(9));
        assert_eq!(bus.port(0x1001), Some(8));
        assert_eq!(bus.port(0x1002), Some(3), "第三个字节不该被动过");
    }
}
