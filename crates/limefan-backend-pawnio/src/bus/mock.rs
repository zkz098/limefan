// SPDX-License-Identifier: GPL-3.0-or-later
//! 内存里的寄存器总线。
//!
//! 芯片驱动的全部逻辑（探测型号、切 bank、读温度、写 PWM）都跑在这个之上，
//! 于是它能在 Linux 上被测试 —— 包括真机上几乎复现不了的那些路径：
//! "寄存器读回 0xFF"、"芯片 ID 不认识"、"端口被拒"、"BAR 是 0"。
//!
//! 模型刻意贴近真机：
//!
//! * 配置寄存器是 `(slot, LDN, reg)` 三元组；写 `reg = 0x07` 就是切 LDN（真机上
//!   这就是设备选择寄存器）；
//! * 芯片 ID / 版本（0x20 / 0x21）是**槽级**的，与 LDN 无关；
//! * 没定义过的寄存器返回 `undefined`（默认 0xFF，真机上未实现的寄存器就是它）；
//! * `find_bars` 之后才允许通过 `pio_inb/outb` 访问扩展寄存器，而且**只允许
//!   已发现的那几个 8 字节范围**（真机上 LpcIO 的 `is_port_allowed` 就是这么判的）。

use std::collections::{BTreeMap, BTreeSet};

use super::{BusError, BusOp, RegisterBus};

/// bank 选择寄存器的编号（写进索引口时表示"下一次写数据口是切 bank"）。
pub const BANK_SELECT_REGISTER: u8 = 0x4E;

/// 一个 BAR 的访问方式。
///
/// **为什么 mock 必须忠实模拟这些**：不模拟的话，芯片驱动通过索引/数据口读到的
/// 永远只是"上一次写进数据口的字节"，于是所有芯片层的测试都变成假绿 ——
/// 第一版就是这样，温度读到 4 °C 而期望是 45 °C。后来 EC 空间那一套又踩了同一个坑。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarKind {
    /// 普通端口范围：一个地址一个字节。
    Plain,
    /// 分 bank 的索引/数据窗口（NCT67xx 的硬件监控 BAR）：
    /// 往索引口写寄存器号、往数据口读写值；往索引口写 `0x4E` 表示"下一次写数据口是切 bank"。
    IndexData { index_offset: u16, data_offset: u16 },
    /// EC 空间（NCT668x）：页 / 索引 / 数据三个端口，而且**访问前要先抢到它**
    /// （页端口读回空闲标志才能用，用完写回空闲标志）。
    EcSpace { page_offset: u16, index_offset: u16, data_offset: u16 },
}

impl BarKind {
    /// EC 空间里"空闲"的标志值。
    pub const EC_IDLE: u8 = 0xFF;
}

/// 一个 BAR。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarSpec {
    pub base: u16,
    pub kind: BarKind,
}

/// 内存里的 Super I/O。
#[derive(Debug, Clone)]
pub struct MockBus {
    /// slot → (芯片 ID, 版本)。
    chip_ids: BTreeMap<u8, (u8, u8)>,
    /// (slot, LDN, reg) → 值。
    registers: BTreeMap<(u8, u8, u8), u8>,
    /// (slot, LDN) → BAR。
    bars: BTreeMap<(u8, u8), BarSpec>,
    /// BAR 基址 → 当前 bank。
    bank: BTreeMap<u16, u8>,
    /// BAR 基址 → 索引口当前的值。
    index: BTreeMap<u16, u8>,
    /// (BAR 基址, bank, 寄存器) → 值。
    banked: BTreeMap<(u16, u8, u8), u8>,
    /// BAR 基址 → EC 空间的当前页。
    ec_page: BTreeMap<u16, u8>,
    /// (BAR 基址, 页, 索引) → 值。
    ec: BTreeMap<(u16, u8, u8), u8>,
    /// EC 空间被别人占着（测试"等空闲"的超时路径用）。
    ec_busy: BTreeSet<u16>,
    /// 端口空间。
    ports: BTreeMap<u16, u8>,
    /// 未定义寄存器的返回值。
    undefined: u8,
    /// 当前选中的槽。
    slot: Option<u8>,
    /// 当前 LDN。
    ldn: u8,
    /// `find_bars` 之后允许访问的端口范围（按 8 字节对齐）。
    allowed: BTreeSet<u16>,
    /// 访问日志（与 fixture 同构）。
    log: Vec<BusOp>,
    /// 强制拒绝的端口（模拟 `is_port_allowed` 的拒绝）。
    denied: BTreeSet<u16>,
    /// 只在这些槽上放芯片；其它槽的 0x20 读回 0xFF。
    present: BTreeSet<u8>,
}

impl Default for MockBus {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBus {
    /// 一台"什么都没有"的机器：任何寄存器都读回 0xFF。
    #[must_use]
    pub fn new() -> Self {
        Self {
            chip_ids: BTreeMap::new(),
            registers: BTreeMap::new(),
            bars: BTreeMap::new(),
            bank: BTreeMap::new(),
            index: BTreeMap::new(),
            banked: BTreeMap::new(),
            ec_page: BTreeMap::new(),
            ec: BTreeMap::new(),
            ec_busy: BTreeSet::new(),
            ports: BTreeMap::new(),
            undefined: 0xFF,
            slot: None,
            ldn: 0,
            allowed: BTreeSet::new(),
            log: Vec::new(),
            denied: BTreeSet::new(),
            present: BTreeSet::new(),
        }
    }

    /// 在某个槽上放一颗芯片。
    pub fn add_chip(&mut self, slot: u8, chip_id: u8, revision: u8) {
        self.chip_ids.insert(slot, (chip_id, revision));
        self.present.insert(slot);
    }

    /// 未定义寄存器的返回值（真机上是 0xFF）。
    pub fn set_undefined(&mut self, value: u8) {
        self.undefined = value;
    }

    /// 设置一个配置寄存器。
    pub fn set_register(&mut self, slot: u8, ldn: u8, reg: u8, value: u8) {
        self.registers.insert((slot, ldn, reg), value);
    }

    /// 读取一个配置寄存器（测试断言用，不记日志）。
    #[must_use]
    pub fn register(&self, slot: u8, ldn: u8, reg: u8) -> Option<u8> {
        self.registers.get(&(slot, ldn, reg)).copied()
    }

    /// 注册硬件监控 BAR：索引口在 `base + 5`、数据口在 `base + 6`，分 bank 访问。
    pub fn add_bar(&mut self, slot: u8, ldn: u8, base: u16) {
        self.bars.insert(
            (slot, ldn),
            BarSpec { base, kind: BarKind::IndexData { index_offset: 0x05, data_offset: 0x06 } },
        );
    }

    /// 注册一个普通端口范围（不分 bank）。
    pub fn add_plain_bar(&mut self, slot: u8, ldn: u8, base: u16) {
        self.bars.insert((slot, ldn), BarSpec { base, kind: BarKind::Plain });
    }

    /// 注册 EC 空间（NCT668x）：页/索引/数据在 `base + 4/5/6`。
    pub fn add_ec_bar(&mut self, slot: u8, ldn: u8, base: u16) {
        self.bars.insert(
            (slot, ldn),
            BarSpec {
                base,
                kind: BarKind::EcSpace { page_offset: 0x04, index_offset: 0x05, data_offset: 0x06 },
            },
        );
    }

    /// 设置一个 EC 寄存器（`address` 的高字节是页、低字节是索引）。
    pub fn set_ec(&mut self, base: u16, address: u16, value: u8) {
        self.ec.insert((base, (address >> 8) as u8, (address & 0xFF) as u8), value);
    }

    /// 读一个 EC 寄存器（测试断言用）。
    #[must_use]
    pub fn ec(&self, base: u16, address: u16) -> Option<u8> {
        self.ec.get(&(base, (address >> 8) as u8, (address & 0xFF) as u8)).copied()
    }

    /// 让 EC 空间看起来"被别人占着"（测试等空闲的超时路径）。
    pub fn set_ec_busy(&mut self, base: u16, busy: bool) {
        if busy {
            self.ec_busy.insert(base);
        } else {
            self.ec_busy.remove(&base);
        }
    }

    /// 直接设置一个"带 bank 的"扩展寄存器。
    ///
    /// `address` 的高字节是 bank、低字节是寄存器 —— 与芯片驱动的寻址方式一致。
    pub fn set_banked(&mut self, base: u16, address: u16, value: u8) {
        self.banked.insert((base, (address >> 8) as u8, (address & 0xFF) as u8), value);
    }

    /// 读一个"带 bank 的"扩展寄存器（测试断言用）。
    #[must_use]
    pub fn banked(&self, base: u16, address: u16) -> Option<u8> {
        self.banked.get(&(base, (address >> 8) as u8, (address & 0xFF) as u8)).copied()
    }

    /// 找到某个端口所属的 BAR。
    fn bar_for(&self, port: u16) -> Option<BarSpec> {
        self.bars.values().copied().find(|spec| (spec.base & 0xFFF8) == (port & 0xFFF8))
    }

    /// 设置一个端口的值。
    pub fn set_port(&mut self, port: u16, value: u8) {
        self.ports.insert(port, value);
    }

    /// 读取一个端口（测试断言用）。
    #[must_use]
    pub fn port(&self, port: u16) -> Option<u8> {
        self.ports.get(&port).copied()
    }

    /// 让这些端口一直返回"拒绝访问"。
    pub fn deny_ports(&mut self, ports: impl IntoIterator<Item = u16>) {
        self.denied.extend(ports);
    }

    /// 把已注册的 BAR 都换成"普通端口范围"（某些测试只关心端口读写）。
    #[must_use]
    pub fn into_plain(self) -> Self {
        let mut bars = self.bars;
        for spec in bars.values_mut() {
            spec.kind = BarKind::Plain;
        }
        Self { bars, ..self }
    }

    /// 访问日志。
    #[must_use]
    pub fn log(&self) -> &[BusOp] {
        &self.log
    }

    /// 清空日志（准备录下一段）。
    pub fn clear_log(&mut self) {
        self.log.clear();
    }

    /// 当前 LDN。
    #[must_use]
    pub const fn ldn(&self) -> u8 {
        self.ldn
    }

    fn record(&mut self, op: BusOp) {
        self.log.push(op);
    }

    /// 读一个配置寄存器，**不记日志**（供 `superio_inw` 内部复用）。
    ///
    /// 日志必须记录 trait 层面的调用：真机的 `ioctl_superio_inw` 是一次调用，
    /// 而 mock 用两次 `inb` 实现它 —— 如果 mock 把两次 `inb` 也记下来，
    /// mock 录出来的 fixture 就与真机录出来的对不上，fixture 也就没法互相替换。
    fn inb(&self, reg: u8) -> Result<u8, BusError> {
        let slot = self.require_slot()?;
        Ok(match reg {
            0x20 => self.chip_ids.get(&slot).map_or(0xFF, |(id, _)| *id),
            0x21 => self.chip_ids.get(&slot).map_or(0xFF, |(_, revision)| *revision),
            0x07 => self.ldn,
            _ => self.registers.get(&(slot, self.ldn, reg)).copied().unwrap_or(self.undefined),
        })
    }

    fn require_slot(&self) -> Result<u8, BusError> {
        self.slot.ok_or_else(|| BusError::NotReady("还没有 select_slot".into()))
    }

    fn is_allowed(&self, port: u16) -> bool {
        if self.denied.contains(&port) {
            return false;
        }
        // 模块的 `is_port_allowed` 特意放行了**当前配置端口对**（进/出配置模式的
        // 键序列就是往它写的）与 ASUS EC 的两个固定端口。
        if let Some(slot) = self.slot {
            let config = 0x2E + 0x20 * u16::from(slot);
            if port == config || port == config + 1 {
                return true;
            }
        }
        if port == 0x25C || port == 0x25D {
            return true;
        }
        // 其余按真机的判定："8 字节对齐后落在某个已发现的 BAR 里"。
        self.allowed.contains(&(port & 0xFFF8))
    }
}

impl RegisterBus for MockBus {
    fn select_slot(&mut self, slot: u8) -> Result<(), BusError> {
        if slot > 1 {
            return Err(BusError::Mock(format!("LPC 槽只能是 0 或 1，收到 {slot}")));
        }
        self.slot = Some(slot);
        self.ldn = 0;
        // 真机的 `ioctl_select_slot` 会 reset()：BAR 作废。
        self.allowed.clear();
        self.record(BusOp::SelectSlot { slot });
        Ok(())
    }

    fn find_bars(&mut self) -> Result<(), BusError> {
        let slot = self.require_slot()?;
        // 真机在芯片 ID 无效时会返回 STATUS_NOT_FOUND。
        match self.chip_ids.get(&slot) {
            Some((id, _)) if *id != 0x00 && *id != 0xFF => {}
            Some((id, _)) => {
                return Err(BusError::Driver(format!("芯片 ID {id:#04X} 无效，没有进入配置模式")));
            }
            None => return Err(BusError::Driver(format!("槽 {slot} 上没有芯片"))),
        }
        self.allowed.clear();
        for ((bar_slot, _ldn), spec) in &self.bars {
            if *bar_slot == slot {
                // 每个 BAR 按 8 字节对齐后整段允许（与 LpcIO 一致）。
                self.allowed.insert(spec.base & 0xFFF8);
            }
        }
        // **真机的副作用**：`LpcIO` 的 `find_bars` 会遍历 LDN 0..0xFE 来找基址，
        // 遍历完把 LDN 留在最后一个上面。不模拟这一条的话，"忘了重新选 LDN"
        // 这种 bug 在 mock 上永远不会暴露 —— 而真机上表现为基址读到 0xFFFF。
        self.ldn = 0xFE;
        self.record(BusOp::FindBars);
        Ok(())
    }

    fn superio_inb(&mut self, reg: u8) -> Result<u8, BusError> {
        let value = self.inb(reg)?;
        self.record(BusOp::SuperioInb { reg, value });
        Ok(value)
    }

    fn superio_inw(&mut self, reg: u8) -> Result<u16, BusError> {
        // 与模块一致：大端 (inb(reg) << 8) | inb(reg + 1)
        let high = self.inb(reg)?;
        let low = self.inb(reg.wrapping_add(1))?;
        let value = (u16::from(high) << 8) | u16::from(low);
        // **只记一条**：trait 层面就是一次调用。
        self.record(BusOp::SuperioInw { reg, value });
        Ok(value)
    }

    fn superio_outb(&mut self, reg: u8, value: u8) -> Result<(), BusError> {
        let slot = self.require_slot()?;
        if reg == 0x07 {
            // 设备选择寄存器：真机上就是切 LDN。
            self.ldn = value;
        } else {
            self.registers.insert((slot, self.ldn, reg), value);
        }
        self.record(BusOp::SuperioOutb { reg, value });
        Ok(())
    }

    fn pio_inb(&mut self, port: u16) -> Result<u8, BusError> {
        self.require_slot()?;
        if !self.is_allowed(port) {
            return Err(BusError::AccessDenied {
                target: format!("{port:#06X}"),
                reason: "不在已发现的 BAR 里".into(),
            });
        }
        let value = match self.bar_for(port) {
            Some(spec) => match spec.kind {
                BarKind::IndexData { index_offset, data_offset } => {
                    if port == spec.base + data_offset {
                        let index = self.index.get(&spec.base).copied().unwrap_or(0);
                        let bank = self.bank.get(&spec.base).copied().unwrap_or(0);
                        if index == BANK_SELECT_REGISTER {
                            bank
                        } else {
                            self.banked.get(&(spec.base, bank, index)).copied().unwrap_or(self.undefined)
                        }
                    } else if port == spec.base + index_offset {
                        // 索引口本身没有"值"可读，真机上读它没有意义
                        self.undefined
                    } else {
                        self.ports.get(&port).copied().unwrap_or(self.undefined)
                    }
                }
                BarKind::EcSpace { page_offset, data_offset, .. } => {
                    if port == spec.base + page_offset {
                        // 页端口读回的是"空闲标志"：被占着时返回一个非 0xFF 的值
                        if self.ec_busy.contains(&spec.base) { 0x00 } else { BarKind::EC_IDLE }
                    } else if port == spec.base + data_offset {
                        let page = self.ec_page.get(&spec.base).copied().unwrap_or(0);
                        let index = self.index.get(&spec.base).copied().unwrap_or(0);
                        self.ec.get(&(spec.base, page, index)).copied().unwrap_or(self.undefined)
                    } else {
                        self.ports.get(&port).copied().unwrap_or(self.undefined)
                    }
                }
                BarKind::Plain => self.ports.get(&port).copied().unwrap_or(self.undefined),
            },
            None => self.ports.get(&port).copied().unwrap_or(self.undefined),
        };
        self.record(BusOp::PioInb { port, value });
        Ok(value)
    }

    fn pio_outb(&mut self, port: u16, value: u8) -> Result<(), BusError> {
        self.require_slot()?;
        if !self.is_allowed(port) {
            return Err(BusError::AccessDenied {
                target: format!("{port:#06X}"),
                reason: "不在已发现的 BAR 里".into(),
            });
        }
        match self.bar_for(port) {
            Some(spec) => match spec.kind {
                BarKind::IndexData { index_offset, data_offset } => {
                    if port == spec.base + index_offset {
                        self.index.insert(spec.base, value);
                    } else if port == spec.base + data_offset {
                        let index = self.index.get(&spec.base).copied().unwrap_or(0);
                        if index == BANK_SELECT_REGISTER {
                            self.bank.insert(spec.base, value);
                        } else {
                            let bank = self.bank.get(&spec.base).copied().unwrap_or(0);
                            self.banked.insert((spec.base, bank, index), value);
                        }
                    } else {
                        self.ports.insert(port, value);
                    }
                }
                BarKind::EcSpace { page_offset, index_offset, data_offset } => {
                    if port == spec.base + page_offset {
                        // 写空闲标志 = 释放；写别的值 = 切页
                        if value == BarKind::EC_IDLE {
                            self.ec_busy.remove(&spec.base);
                        } else {
                            self.ec_page.insert(spec.base, value);
                        }
                    } else if port == spec.base + index_offset {
                        self.index.insert(spec.base, value);
                    } else if port == spec.base + data_offset {
                        let page = self.ec_page.get(&spec.base).copied().unwrap_or(0);
                        let index = self.index.get(&spec.base).copied().unwrap_or(0);
                        self.ec.insert((spec.base, page, index), value);
                    } else {
                        self.ports.insert(port, value);
                    }
                }
                BarKind::Plain => {
                    self.ports.insert(port, value);
                }
            },
            None => {
                self.ports.insert(port, value);
            }
        }
        self.record(BusOp::PioOutb { port, value });
        Ok(())
    }

    fn access_log(&self) -> Option<&[BusOp]> {
        Some(&self.log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bus() -> MockBus {
        let mut bus = MockBus::new();
        bus.add_chip(0, 0xD4, 0x51); // 假装是 NCT6701D
        bus
    }

    #[test]
    fn the_chip_id_is_visible_after_selecting_the_slot() {
        let mut bus = bus();
        assert_eq!(bus.superio_inb(0x20).unwrap_err(), BusError::NotReady("还没有 select_slot".into()));
        bus.select_slot(0).unwrap();
        assert_eq!(bus.superio_inb(0x20).unwrap(), 0xD4);
        assert_eq!(bus.superio_inb(0x21).unwrap(), 0x51);
    }

    #[test]
    fn an_empty_slot_reads_back_0xff() {
        let mut bus = bus();
        bus.select_slot(1).unwrap();
        assert_eq!(bus.superio_inb(0x20).unwrap(), 0xFF, "空槽的芯片 ID 是 0xFF");
    }

    #[test]
    fn writing_register_7_selects_the_ldn() {
        let mut bus = bus();
        bus.select_slot(0).unwrap();
        bus.superio_outb(0x07, 0x0B).unwrap();
        assert_eq!(bus.ldn(), 0x0B);
        // 不同 LDN 上的同一个寄存器是**不同**的寄存器
        bus.set_register(0, 0x0B, 0x30, 0x11);
        bus.set_register(0, 0x09, 0x30, 0x22);
        assert_eq!(bus.superio_inb(0x30).unwrap(), 0x11);
        bus.superio_outb(0x07, 0x09).unwrap();
        assert_eq!(bus.superio_inb(0x30).unwrap(), 0x22);
    }

    #[test]
    fn undefined_registers_read_back_the_default() {
        let mut bus = bus();
        bus.select_slot(0).unwrap();
        assert_eq!(bus.superio_inb(0xFE).unwrap(), 0xFF);
        bus.set_undefined(0x00);
        assert_eq!(bus.superio_inb(0xFE).unwrap(), 0x00);
    }

    #[test]
    fn word_reads_are_big_endian_like_the_module() {
        let mut bus = bus();
        bus.select_slot(0).unwrap();
        bus.set_register(0, 0, 0x60, 0x0A);
        bus.set_register(0, 0, 0x61, 0x00);
        assert_eq!(bus.superio_inw(0x60).unwrap(), 0x0A00);
    }

    #[test]
    fn ports_are_only_reachable_after_find_bars() {
        let mut bus = bus();
        // 普通端口范围（不分 bank）—— 这一条测的是"允许范围"的逻辑
        bus.add_plain_bar(0, 0x0B, 0x0A00);
        bus.select_slot(0).unwrap();
        // 还没 find_bars：真机上这里就是 ACCESS_DENIED
        assert!(matches!(bus.pio_inb(0x0A00).unwrap_err(), BusError::AccessDenied { .. }));
        bus.find_bars().unwrap();
        bus.set_port(0x0A05, 0x42);
        assert_eq!(bus.pio_inb(0x0A05).unwrap(), 0x42, "同一个 8 字节范围里的地址都允许");
    }

    #[test]
    fn a_port_outside_every_bar_is_denied() {
        let mut bus = bus();
        bus.add_bar(0, 0x0B, 0x0A00);
        bus.select_slot(0).unwrap();
        bus.find_bars().unwrap();
        assert!(matches!(bus.pio_inb(0x0B00).unwrap_err(), BusError::AccessDenied { .. }));
    }

    #[test]
    fn explicitly_denied_ports_stay_denied() {
        let mut bus = bus();
        bus.add_bar(0, 0x0B, 0x0A00);
        bus.deny_ports([0x0A02]);
        bus.select_slot(0).unwrap();
        bus.find_bars().unwrap();
        assert!(bus.pio_inb(0x0A00).is_ok());
        assert!(matches!(bus.pio_inb(0x0A02).unwrap_err(), BusError::AccessDenied { .. }));
    }

    #[test]
    fn selecting_a_slot_again_invalidates_the_bars() {
        let mut bus = bus();
        bus.add_bar(0, 0x0B, 0x0A00);
        bus.select_slot(0).unwrap();
        bus.find_bars().unwrap();
        assert!(bus.pio_inb(0x0A00).is_ok());
        bus.select_slot(0).unwrap();
        assert!(matches!(bus.pio_inb(0x0A00).unwrap_err(), BusError::AccessDenied { .. }));
    }

    /// `find_bars` 会把 LDN 留在最后一个上 —— 这是真机的副作用，
    /// 不模拟它的话，"忘了重新选 LDN"这种 bug 在 mock 上永远不会暴露。
    #[test]
    fn find_bars_leaves_the_ldn_where_the_real_module_does() {
        let mut bus = bus();
        bus.add_bar(0, 0x0B, 0x0A00);
        bus.select_slot(0).unwrap();
        bus.superio_outb(0x07, 0x0B).unwrap();
        assert_eq!(bus.ldn(), 0x0B);
        bus.find_bars().unwrap();
        assert_eq!(bus.ldn(), 0xFE, "真机的 find_bars 遍历完 LDN 会留在 0xFE");
    }

    #[test]
    fn find_bars_reports_an_invalid_chip_id() {
        let mut bus = MockBus::new();
        bus.add_chip(0, 0x00, 0x00);
        bus.select_slot(0).unwrap();
        let error = bus.find_bars().unwrap_err();
        assert!(error.to_string().contains("没有进入配置模式"), "{error}");
    }

    #[test]
    fn every_access_is_logged() {
        let mut bus = bus();
        bus.add_bar(0, 0x0B, 0x0A00);
        bus.select_slot(0).unwrap();
        bus.find_bars().unwrap();
        bus.superio_outb(0x07, 0x0B).unwrap();
        bus.set_port(0x0A01, 7);
        bus.pio_inb(0x0A01).unwrap();
        bus.clear_log();
        assert!(bus.log().is_empty());

        bus.superio_inb(0x20).unwrap();
        assert_eq!(bus.log(), &[BusOp::SuperioInb { reg: 0x20, value: 0xD4 }]);
    }
}
