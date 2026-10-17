// SPDX-License-Identifier: GPL-3.0-or-later
//! 真机实现：通过 PawnIO 的 `LpcIO` 模块做端口 I/O。
//!
//! # 契约（来自模块源码，逐条被测试锁住）
//!
//! | 函数 | `in` | `out` |
//! |---|---|---|
//! | `ioctl_select_slot` | `[slot]` | — |
//! | `ioctl_find_bars` | — | — |
//! | `ioctl_pio_inb` | `[port]` | `[value]` |
//! | `ioctl_pio_outb` | `[port, value]` | — |
//! | `ioctl_superio_inb` | `[reg]` | `[value]` |
//! | `ioctl_superio_inw` | `[reg]` | `[value]` |
//! | `ioctl_superio_outb` | `[reg, value]` | — |
//!
//! `in_size` / `out_size` 是**条目数**（`u64` 的个数），不是字节数。写错这个
//! 会得到一个"能跑但结果全错"的后端，所以每条都配了测试。
//!
//! # ISA 总线互斥体
//!
//! 模块的文档反复提到：调用前应当持有 `\BaseNamedObjects\Access_ISABUS.HTP.Method`
//! 这个 mutant。这是 Super I/O 寄存器访问的**进程间**互斥体 —— 别的监控软件
//! （HWiNFO、AIDA64）也用它。不遵守的后果是两边同时改配置寄存器、读到对方的中间
//! 状态（表现为读数乱跳，甚至写错寄存器）。
//!
//! 这个互斥体由 [`crate::bus::pawnio::IsaBusLock`] 负责，在 b3 里接上真机；
//! 这里先把接口留出来，并让 [`PawnIoBus`] 能拿到一个可选的守卫。

use crate::pawnio::device::PawnIoDevice;
use crate::pawnio::error::PawnIoError;
use crate::pawnio::modules;

use super::{BusError, RegisterBus};

/// 通过 PawnIO 访问 Super I/O / LPC 的总线。
pub struct PawnIoBus {
    device: PawnIoDevice,
    /// 当前选中的槽（诊断用；真值在模块内部）。
    slot: Option<u8>,
    /// 已经找过 BAR 了吗？`select_slot` 会重置模块状态，所以这里也要跟着清。
    bars_found: bool,
}

impl std::fmt::Debug for PawnIoBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PawnIoBus")
            .field("device", &self.device)
            .field("slot", &self.slot)
            .field("bars_found", &self.bars_found)
            .finish()
    }
}

impl PawnIoBus {
    /// 打开设备并加载 `LpcIO` 模块。
    pub fn open(device: PawnIoDevice) -> Result<Self, PawnIoError> {
        let mut device = device;
        device.load_module(modules::LPC_IO.name, modules::LPC_IO.bytes)?;
        Ok(Self { device, slot: None, bars_found: false })
    }

    /// 已经加载的模块名。
    #[must_use]
    pub fn module(&self) -> Option<&str> {
        self.device.module()
    }

    /// 驱动版本 `(major, minor, patch)`。
    pub fn driver_version(&self) -> Result<(u32, u32, u32), PawnIoError> {
        self.device.version()
    }

    #[must_use]
    pub fn slot(&self) -> Option<u8> {
        self.slot
    }

    #[must_use]
    pub fn bars_found(&self) -> bool {
        self.bars_found
    }

    /// 把 PawnIO 的错误翻译成总线错误。
    fn map(error: PawnIoError, target: impl std::fmt::Display) -> BusError {
        match error {
            PawnIoError::NotReady(detail) => BusError::NotReady(detail),
            PawnIoError::AccessDenied(detail) => {
                BusError::AccessDenied { target: target.to_string(), reason: detail }
            }
            other => BusError::Driver(other.to_string()),
        }
    }
}

impl RegisterBus for PawnIoBus {
    fn select_slot(&mut self, slot: u8) -> Result<(), BusError> {
        // 模块只接受 0 和 1；在这里挡住，错误信息比驱动给的清楚。
        if slot > 1 {
            return Err(BusError::Mock(format!("LPC 槽只能是 0 或 1，收到 {slot}")));
        }
        self.device
            .execute_write("ioctl_select_slot", &[u64::from(slot)])
            .map_err(|error| Self::map(error, format!("ioctl_select_slot({slot})")))?;
        self.slot = Some(slot);
        // `ioctl_select_slot` 内部会 `reset()`：BAR 作废，必须重新找。
        self.bars_found = false;
        Ok(())
    }

    fn find_bars(&mut self) -> Result<(), BusError> {
        self.device
            .execute_write("ioctl_find_bars", &[])
            .map_err(|error| Self::map(error, "ioctl_find_bars"))?;
        self.bars_found = true;
        Ok(())
    }

    fn superio_inb(&mut self, reg: u8) -> Result<u8, BusError> {
        let value = self
            .device
            .execute_read("ioctl_superio_inb", &[u64::from(reg)])
            .map_err(|error| Self::map(error, format!("ioctl_superio_inb({reg:#04X})")))?;
        Ok(value as u8)
    }

    fn superio_inw(&mut self, reg: u8) -> Result<u16, BusError> {
        let value = self
            .device
            .execute_read("ioctl_superio_inw", &[u64::from(reg)])
            .map_err(|error| Self::map(error, format!("ioctl_superio_inw({reg:#04X})")))?;
        Ok(value as u16)
    }

    fn superio_outb(&mut self, reg: u8, value: u8) -> Result<(), BusError> {
        self.device
            .execute_write("ioctl_superio_outb", &[u64::from(reg), u64::from(value)])
            .map_err(|error| Self::map(error, format!("ioctl_superio_outb({reg:#04X})")))
    }

    fn pio_inb(&mut self, port: u16) -> Result<u8, BusError> {
        let value = self
            .device
            .execute_read("ioctl_pio_inb", &[u64::from(port)])
            .map_err(|error| Self::map(error, format!("ioctl_pio_inb({port:#06X})")))?;
        Ok(value as u8)
    }

    fn pio_outb(&mut self, port: u16, value: u8) -> Result<(), BusError> {
        self.device
            .execute_write("ioctl_pio_outb", &[u64::from(port), u64::from(value)])
            .map_err(|error| Self::map(error, format!("ioctl_pio_outb({port:#06X})")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pawnio::error::Status;
    use crate::pawnio::ffi::FakePawnIo;

    /// 建一条假驱动上的总线。
    fn bus() -> (PawnIoBus, FakePawnIo) {
        let fake = FakePawnIo::new(0x020200);
        let device = PawnIoDevice::open(Box::new(fake.clone())).unwrap();
        (PawnIoBus::open(device).unwrap(), fake)
    }

    #[test]
    fn opening_loads_the_lpc_io_module() {
        let (bus, fake) = bus();
        assert_eq!(bus.module(), Some("LpcIO"));
        assert_eq!(fake.loaded_size(), modules::LPC_IO.bytes.len());
        assert_eq!(bus.driver_version().unwrap(), (2, 2, 0));
    }

    /// 这一条是这个文件存在的理由：**in/out 的条目数**。
    #[test]
    fn every_ioctl_uses_the_contract_from_the_module_source() {
        let (mut bus, fake) = bus();

        fake.reply("ioctl_superio_inb", &[0xA5]);
        assert_eq!(bus.superio_inb(0x20).unwrap(), 0xA5);
        assert_eq!(fake.last_call(), Some(("ioctl_superio_inb".into(), vec![0x20])));

        fake.reply("ioctl_superio_inw", &[0x1234]);
        assert_eq!(bus.superio_inw(0x60).unwrap(), 0x1234);
        assert_eq!(fake.last_call(), Some(("ioctl_superio_inw".into(), vec![0x60])));

        bus.superio_outb(0x07, 0x0B).unwrap();
        assert_eq!(fake.last_call(), Some(("ioctl_superio_outb".into(), vec![0x07, 0x0B])));

        fake.reply("ioctl_pio_inb", &[0x5A]);
        assert_eq!(bus.pio_inb(0x0A00).unwrap(), 0x5A);
        assert_eq!(fake.last_call(), Some(("ioctl_pio_inb".into(), vec![0x0A00])));

        bus.pio_outb(0x0A01, 0xFF).unwrap();
        assert_eq!(fake.last_call(), Some(("ioctl_pio_outb".into(), vec![0x0A01, 0xFF])));

        bus.select_slot(0).unwrap();
        assert_eq!(fake.last_call(), Some(("ioctl_select_slot".into(), vec![0])));

        bus.find_bars().unwrap();
        assert_eq!(fake.last_call(), Some(("ioctl_find_bars".into(), vec![])));
    }

    #[test]
    fn out_buffers_are_exactly_one_entry_for_reads() {
        let (mut bus, fake) = bus();
        fake.reply("ioctl_superio_inb", &[1]);
        bus.superio_inb(0x20).unwrap();
        let (_, _, out_len) = fake.calls().pop().unwrap();
        assert_eq!(out_len, 1, "读类 ioctl 的 out_size 必须是 1");

        bus.superio_outb(0x07, 1).unwrap();
        let (_, _, out_len) = fake.calls().pop().unwrap();
        assert_eq!(out_len, 0, "写类 ioctl 的 out_size 必须是 0");
    }

    /// 模块里的函数**没写** out 时不能返回 0：0 是合法的寄存器值，
    /// 静默当成"读到 0"会让芯片驱动做出错误判断。
    #[test]
    fn a_function_that_writes_nothing_is_an_error_not_a_zero() {
        let (mut bus, _fake) = bus();
        let error = bus.superio_inb(0x20).unwrap_err();
        assert!(matches!(error, BusError::Driver(_)), "{error:?}");
        assert!(error.to_string().contains("没有写回"), "{error}");
    }

    #[test]
    fn driver_failures_are_classified() {
        let (mut first, fake) = bus();
        fake.fail_with("ioctl_find_bars", Status::DEVICE_NOT_READY);
        assert!(matches!(first.find_bars().unwrap_err(), BusError::NotReady(_)));

        let (mut second, fake) = bus();
        fake.fail_with("ioctl_pio_inb", Status::ACCESS_DENIED);
        let error = second.pio_inb(0x0CF8).unwrap_err();
        assert!(matches!(error, BusError::AccessDenied { .. }), "{error:?}");
        assert!(error.to_string().contains("0CF8"), "错误里要带上端口：{error}");
    }

    /// `select_slot` 会重置模块：BAR 作废这件事必须反映在状态里，
    /// 否则驱动会以为"已经 find_bars 了"而直接 pio_inb，拿到 ACCESS_DENIED。
    #[test]
    fn selecting_a_slot_invalidates_the_bars() {
        let (mut bus, _fake) = bus();
        bus.find_bars().unwrap();
        assert!(bus.bars_found());
        bus.select_slot(1).unwrap();
        assert!(!bus.bars_found(), "换槽之后必须重新 find_bars");
        assert_eq!(bus.slot(), Some(1));
    }

    #[test]
    fn an_out_of_range_slot_is_rejected_before_touching_the_driver() {
        let (mut bus, fake) = bus();
        let error = bus.select_slot(2).unwrap_err();
        assert!(error.to_string().contains("只能是 0 或 1"), "{error}");
        assert!(fake.calls().iter().all(|(name, _, _)| name != "ioctl_select_slot"));
    }

    #[test]
    fn a_read_before_selecting_a_slot_reports_not_ready() {
        let (mut bus, fake) = bus();
        fake.fail_with("ioctl_superio_inb", Status::DEVICE_NOT_READY);
        let error = bus.superio_inb(0x20).unwrap_err();
        assert!(matches!(error, BusError::NotReady(_)), "{error:?}");
    }
}
