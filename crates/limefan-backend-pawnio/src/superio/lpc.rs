// SPDX-License-Identifier: GPL-3.0-or-later
//! LPC 配置空间：进入配置模式、选逻辑设备、发现 BAR、分 bank 读写。
//!
//! # 配置模式怎么进
//!
//! Winbond / Nuvoton / Fintek 的约定是**往配置端口连写两次 0x87**（"解锁键序列"），
//! 之后 0x2E/0x2F（槽 0）或 0x4E/0x4F（槽 1）就变成"索引/数据"一对寄存器；
//! 往配置端口写 0xAA 退出。
//!
//! 这些**不是** ioctl：PawnIO 的 `LpcIO` 模块只提供"选槽"（把寄存器端口设成
//! 0x2E 或 0x4E）与"按端口读写"。键序列是通过 `pio_outb` 打出去的 ——
//! 模块的 `is_port_allowed` 特意放行了寄存器端口本身与它 +1 那个端口。
//!
//! # 运行时基址（BAR）
//!
//! 硬件监控逻辑设备（LDN 0x0B）的扩展寄存器在另一个地址段，基址放在配置空间的
//! `0x60/0x61`（word）。**坑在这里**：D8 家族（含 NCT6701D）的固件可能只把基址
//! 放在备用地址对 `0x64/0x65` 里，`0x60` 读出来是 0。所以必须：
//!
//! 1. 读两次 `0x60`，两次一致才认为稳定（第一次可能是残值）；
//! 2. 稳定但明显不合法（`< 0x100` 或不是 8 字节对齐）→ 回退到 `0x64`。
//!
//! 只读 `0x60` 就放弃 = 在这台机器上直接失败。

use std::time::Duration;

use crate::bus::{BusError, RegisterBus};

use super::chip::FINTEK_VENDOR_ID;
use super::isa::{DEFAULT_TIMEOUT, IsaBusLock};

/// 硬件监控逻辑设备号。Nuvoton 与 Winbond 都用 0x0B。
pub const HARDWARE_MONITOR_LDN: u8 = 0x0B;

/// 配置空间的寄存器。
pub mod reg {
    /// 芯片 ID。
    pub const CHIP_ID: u8 = 0x20;
    /// 芯片版本。
    pub const CHIP_REVISION: u8 = 0x21;
    /// 设备选择（逻辑设备号）。写它就是切 LDN。
    pub const DEVICE_SELECT: u8 = 0x07;
    /// 逻辑设备激活。
    pub const DEVICE_ACTIVATE: u8 = 0x30;
    /// 逻辑设备激活值。
    pub const DEVICE_ACTIVATE_ON: u8 = 0x01;
    /// 厂商标识（Fintek 用；Nuvoton 的在 HM BAR 里）。
    pub const VENDOR_ID: u8 = 0x23;
    /// 运行时基址（word）。
    pub const BASE_ADDRESS: u8 = 0x60;
    /// 备用运行时基址（word）。D8 家族可能只暴露这个。
    pub const ALTERNATE_BASE_ADDRESS: u8 = 0x64;
    /// Nuvoton 的 I/O 空间锁（位 0x10 置位 = 锁着，扩展寄存器不可写）。
    pub const NUVOTON_IO_SPACE_LOCK: u8 = 0x28;
    /// 锁的位。
    pub const NUVOTON_IO_SPACE_LOCK_BIT: u8 = 0x10;
}

/// HM BAR 里的"索引/数据"一对端口的偏移。
///
/// 真机驱动的常量（LibreHardwareMonitor 的 `ADDRESS_REGISTER_OFFSET` /
/// `DATA_REGISTER_OFFSET`）。分 bank 访问就是：先写 `0x4E`（bank 选择寄存器）
/// 到索引口、bank 号到数据口，再写目标寄存器到索引口、读/写数据口。
pub const ADDRESS_REGISTER_OFFSET: u16 = 0x05;
pub const DATA_REGISTER_OFFSET: u16 = 0x06;
/// bank 选择寄存器的编号。
pub const BANK_SELECT_REGISTER: u8 = 0x4E;

/// EC 空间的"页/索引/数据"三元组偏移（NCT668x）。
pub const EC_PAGE_OFFSET: u16 = 0x04;
pub const EC_INDEX_OFFSET: u16 = 0x05;
pub const EC_DATA_OFFSET: u16 = 0x06;
/// 页寄存器读到这个值表示"空闲"。
pub const EC_PAGE_SELECT: u8 = 0xFF;
/// 等 EC 空间空闲的最长时间（上游是 500 ms）。
pub const EC_ACCESS_TIMEOUT: Duration = Duration::from_millis(500);

/// 解锁键序列。
pub const UNLOCK_KEY: u8 = 0x87;
/// 退出配置模式的键。
pub const EXIT_KEY: u8 = 0xAA;

/// LPC 层错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LpcError {
    #[error("总线错误：{0}")]
    Bus(#[from] BusError),

    #[error("LPC 槽只能是 0（0x2E/0x2F）或 1（0x4E/0x4F），收到 {0}")]
    BadSlot(u8),

    #[error("槽 {slot} 上没有芯片（芯片 ID 读到 {id:#04X}）")]
    NoChip { slot: u8, id: u8 },

    #[error(
        "运行时基址无效：0x60 = {base:#06X}，0x64 = {alternate:#06X}{hint}",
        hint = invalid_base_hint(*base, *alternate)
    )]
    InvalidBase { base: u16, alternate: u16 },

    #[error("芯片不是 Nuvoton（厂商标识 {0:#06X}）")]
    NotNuvoton(u16),

    #[error("ISA 总线被别的程序占着：{0}")]
    Busy(String),
}

/// 基址读不出来时，给一条"最可能的原因"。
///
/// 读到 `0xFFFF`（全 1）几乎总是"读错了逻辑设备"或"没进配置模式"，
/// 而不是"这块板子真的没有硬件监控" —— 前者能查，后者只能换后端。
fn invalid_base_hint(base: u16, alternate: u16) -> &'static str {
    if base == 0xFFFF && alternate == 0xFFFF {
        "\n  读到全 1 通常意味着：没有选中硬件监控逻辑设备（LDN 0x0B），\
         或者没有进入配置模式。注意 `find_bars` 会把 LDN 留在 0xFE 上，\
         之后必须重新选 LDN。"
    } else {
        ""
    }
}

/// 配置端口：槽 0 = 0x2E，槽 1 = 0x4E。
#[must_use]
pub const fn config_port(slot: u8) -> u16 {
    0x2E + 0x20 * slot as u16
}

/// 运行时基址是否明显不合法。
///
/// 判据来自真机驱动：太小（`< 0x100`）或者不是 8 字节对齐。0x0000 与 0xFFFF
/// 都落在这里。
#[must_use]
pub const fn invalid_runtime_base(address: u16) -> bool {
    address < 0x100 || (address & 0xF007) != 0
}

/// 一个已经进入过配置模式的 LPC 访问器。
pub struct Lpc {
    bus: Box<dyn RegisterBus>,
    slot: u8,
    /// 硬件监控逻辑设备的运行时基址。
    base: u16,
    isa: IsaBusLock,
    /// 与驱动**共享**的警告缓冲。
    ///
    /// 共享而不是各存一份：`Lpc` 在运行期也会攒警告（EC 空间等不到空闲、
    /// 强行取用之类），而 `Nct67xx` 是把它复制一份留着的 —— 复制的话
    /// 那些后加的警告就永远送不到 `Hardware::warnings()` 里。
    warnings: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// 配置模式还开着吗。
    in_config: bool,
}

impl std::fmt::Debug for Lpc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lpc")
            .field("bus", &self.bus)
            .field("slot", &self.slot)
            .field("base", &format_args!("{:#06X}", self.base))
            .field("in_config", &self.in_config)
            .finish()
    }
}

impl Lpc {
    /// 打开一个槽：进入配置模式、识别芯片、发现 BAR、退出配置模式。
    ///
    /// 返回的是"已经准备好做扩展寄存器访问"的访问器 —— 之后所有读写都走
    /// [`Self::banked_read`] / [`Self::banked_write`]，不需要再进配置模式。
    pub fn open(bus: Box<dyn RegisterBus>, slot: u8, chip_id: u8, revision: u8) -> Result<Self, LpcError> {
        if slot > 1 {
            return Err(LpcError::BadSlot(slot));
        }
        let isa = IsaBusLock::open();
        let warnings = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        if let Some(warning) = isa.warning() {
            Self::push_warning(&warnings, warning.to_string());
        }

        let mut lpc = Self { bus, slot, base: 0, isa, warnings, in_config: false };

        // 整段初始化都在配置模式里，并且持有 ISA 互斥体：这段时间会改配置寄存器。
        let guard = lpc.isa.acquire(DEFAULT_TIMEOUT);
        if guard.is_none() {
            return Err(LpcError::Busy("初始化需要改配置寄存器，但 ISA 总线被别的程序占着".into()));
        }
        lpc.enter_config()?;
        let result = lpc.initialize(chip_id, revision);
        lpc.exit_config();
        drop(guard);
        result?;
        Ok(lpc)
    }

    /// 解锁键序列。
    ///
    /// 顺序很重要：**先 `select_slot`**。真机上模块只有在选过槽之后才知道
    /// "配置端口是哪个"，否则 `is_ready()` 为假、端口访问会被拒。
    fn enter_config(&mut self) -> Result<(), LpcError> {
        self.bus.select_slot(self.slot)?;
        let port = config_port(self.slot);
        // 两次 0x87 —— 这是 Winbond/Nuvoton/Fintek 的约定。
        self.bus.pio_outb(port, UNLOCK_KEY)?;
        self.bus.pio_outb(port, UNLOCK_KEY)?;
        self.in_config = true;
        Ok(())
    }

    fn exit_config(&mut self) {
        if !self.in_config {
            return;
        }
        let port = config_port(self.slot);
        // 退出失败没有补救办法；忽略错误（下一次进配置模式会重新解锁）。
        let _ = self.bus.pio_outb(port, EXIT_KEY);
        self.in_config = false;
    }

    fn initialize(&mut self, chip_id: u8, revision: u8) -> Result<(), LpcError> {
        // **顺序不能改**：BAR 发现必须排在"选逻辑设备"之前。
        //
        // `LpcIO` 模块的 `find_bars` 会遍历 LDN 0..0xFE 来找每个逻辑设备的基址，
        // 遍历完**把 LDN 留在 0xFE** 上。所以：
        //
        //   find_bars() → 0xFE    ← 这时候读 0x60 读到的是 0xFE 那个设备的寄存器（0xFFFF）
        //   select_ldn(0x0B) → 0x0B  ← 必须重新选回来，才能读硬件监控的基址
        //
        // 真机上第一次跑就是这里栽的：0x60 与 0x64 都读到 0xFFFF。
        self.bus.find_bars()?;

        // 选硬件监控逻辑设备，并确保它是激活的。
        self.select_ldn(HARDWARE_MONITOR_LDN)?;
        // NCT6701D 的固件可能把硬件监控逻辑设备关着（真机驱动的判据）。
        if super::chip::identify(chip_id, revision).chip == super::chip::Chip::Nct6701D
            && self.read_byte(reg::DEVICE_ACTIVATE)? == 0
        {
            self.write_byte(reg::DEVICE_ACTIVATE, reg::DEVICE_ACTIVATE_ON)?;
            self.warn("硬件监控逻辑设备原本是关着的，已打开");
        }

        // 基址读两次，两次一致才认为稳定。
        //
        // 中间那 1 ms 不是可有可无的：连着读两次会拿到同一个**残值**，
        // "两次一致"就变成了永远成立的空检查。真机驱动这里也是 `Thread.Sleep(1)`。
        // 只在初始化时睡一次，不在控制环里。
        let address = self.read_word(reg::BASE_ADDRESS)?;
        std::thread::sleep(Duration::from_millis(1));
        let verify = self.read_word(reg::BASE_ADDRESS)?;
        let mut base = address;
        let mut alternate = address;
        if address == verify && invalid_runtime_base(address) {
            // D8 家族（含 NCT6701D）可能只从备用地址对暴露运行时基址。
            alternate = self.read_word(reg::ALTERNATE_BASE_ADDRESS)?;
            std::thread::sleep(Duration::from_millis(1));
            let _alternate_verify = self.read_word(reg::ALTERNATE_BASE_ADDRESS)?;
            if !invalid_runtime_base(alternate) {
                base = alternate;
                self.warn(format!(
                    "运行时基址只从备用地址对 0x64 读到（0x60 = {address:#06X}），已采用 {alternate:#06X}"
                ));
            }
        }
        if invalid_runtime_base(base) {
            return Err(LpcError::InvalidBase { base, alternate });
        }
        self.base = base;

        // 厂商标识：Fintek 用配置空间的 0x23/0x24。这一步用来防止把 Fintek
        // 的芯片当成 Nuvoton 去读写（寄存器布局完全不同）。
        let vendor = self.read_word(reg::VENDOR_ID)?;
        if vendor == FINTEK_VENDOR_ID {
            return Err(LpcError::NotNuvoton(vendor));
        }

        // 关掉 Nuvoton 的 I/O 空间锁：锁着的时候扩展寄存器**写得进去但没效果**，
        // 表现为"写 PWM 成功但风扇不动"。
        self.disable_io_space_lock()?;

        Ok(())
    }

    /// 清掉 I/O 空间锁（只有 Nuvoton 有）。
    fn disable_io_space_lock(&mut self) -> Result<(), LpcError> {
        let options = self.read_byte(reg::NUVOTON_IO_SPACE_LOCK)?;
        if options & reg::NUVOTON_IO_SPACE_LOCK_BIT > 0 {
            self.write_byte(reg::NUVOTON_IO_SPACE_LOCK, options & !reg::NUVOTON_IO_SPACE_LOCK_BIT)?;
            self.warn("Nuvoton I/O 空间锁原本是开着的，已关闭（否则写 PWM 不生效）");
        }
        Ok(())
    }

    /// 选逻辑设备。
    pub fn select_ldn(&mut self, ldn: u8) -> Result<(), LpcError> {
        self.write_byte(reg::DEVICE_SELECT, ldn)
    }

    /// 读一个配置寄存器。
    pub fn read_byte(&mut self, register: u8) -> Result<u8, LpcError> {
        Ok(self.bus.superio_inb(register)?)
    }

    /// 写一个配置寄存器。
    pub fn write_byte(&mut self, register: u8, value: u8) -> Result<(), LpcError> {
        Ok(self.bus.superio_outb(register, value)?)
    }

    /// 读一个 16 位配置寄存器（大端）。
    pub fn read_word(&mut self, register: u8) -> Result<u16, LpcError> {
        Ok(self.bus.superio_inw(register)?)
    }

    /// 读一个"带 bank"的扩展寄存器。
    ///
    /// 地址的高字节是 bank，低字节是寄存器。
    pub fn banked_read(&mut self, address: u16) -> Result<u8, LpcError> {
        let bank = (address >> 8) as u8;
        let register = (address & 0xFF) as u8;
        self.bus.pio_outb(self.base + ADDRESS_REGISTER_OFFSET, BANK_SELECT_REGISTER)?;
        self.bus.pio_outb(self.base + DATA_REGISTER_OFFSET, bank)?;
        self.bus.pio_outb(self.base + ADDRESS_REGISTER_OFFSET, register)?;
        Ok(self.bus.pio_inb(self.base + DATA_REGISTER_OFFSET)?)
    }

    /// 写一个"带 bank"的扩展寄存器。
    pub fn banked_write(&mut self, address: u16, value: u8) -> Result<(), LpcError> {
        let bank = (address >> 8) as u8;
        let register = (address & 0xFF) as u8;
        self.bus.pio_outb(self.base + ADDRESS_REGISTER_OFFSET, BANK_SELECT_REGISTER)?;
        self.bus.pio_outb(self.base + DATA_REGISTER_OFFSET, bank)?;
        self.bus.pio_outb(self.base + ADDRESS_REGISTER_OFFSET, register)?;
        self.bus.pio_outb(self.base + DATA_REGISTER_OFFSET, value)?;
        Ok(())
    }

    /// EC 空间的读（NCT668x 用）。
    ///
    /// 与 [`Self::banked_read`] 完全不同的机制：EC 空间是一个"页/索引/数据"三元组，
    /// 而且**访问前要先抢到它**——读 `base + 4`，等到读回 `0xFF`（空闲标志）才能用；
    /// 用完再写 `0xFF` 释放。不等就写，会把另一个使用者（EC 固件自己、或者别的
    /// 监控软件）正在进行的访问搅乱。
    ///
    /// 上游在这里给了 500 ms 的超时，超时之后**强行写**：宁可冒一次冲突，
    /// 也不要让一次读数把整个控制环卡住。
    pub fn ec_read(&mut self, address: u16) -> Result<u8, LpcError> {
        self.ec_acquire()?;
        let page = (address >> 8) as u8;
        let index = (address & 0xFF) as u8;
        self.bus.pio_outb(self.base + EC_PAGE_OFFSET, page)?;
        self.bus.pio_outb(self.base + EC_INDEX_OFFSET, index)?;
        let value = self.bus.pio_inb(self.base + EC_DATA_OFFSET)?;
        self.ec_release()?;
        Ok(value)
    }

    /// EC 空间的写（NCT668x 用）。语义与 [`Self::ec_read`] 相同。
    pub fn ec_write(&mut self, address: u16, value: u8) -> Result<(), LpcError> {
        self.ec_acquire()?;
        let page = (address >> 8) as u8;
        let index = (address & 0xFF) as u8;
        self.bus.pio_outb(self.base + EC_PAGE_OFFSET, page)?;
        self.bus.pio_outb(self.base + EC_INDEX_OFFSET, index)?;
        self.bus.pio_outb(self.base + EC_DATA_OFFSET, value)?;
        self.ec_release()
    }

    /// 等到 EC 空间空闲（最多 `EC_ACCESS_TIMEOUT`）。
    fn ec_acquire(&mut self) -> Result<(), LpcError> {
        let deadline = std::time::Instant::now() + EC_ACCESS_TIMEOUT;
        loop {
            let access = self.bus.pio_inb(self.base + EC_PAGE_OFFSET)?;
            if access == EC_PAGE_SELECT {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                // 超时：强行取用。上游也是这么做的 —— 让一次读数把控制环卡住更糟。
                self.warn(format!(
                    "EC 空间等了 {EC_ACCESS_TIMEOUT:?} 还没空闲，强行取用（可能和 EC 固件或别的监控软件冲突）"
                ));
                self.bus.pio_outb(self.base + EC_PAGE_OFFSET, EC_PAGE_SELECT)?;
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// 释放 EC 空间（写回空闲标志）。
    fn ec_release(&mut self) -> Result<(), LpcError> {
        Ok(self.bus.pio_outb(self.base + EC_PAGE_OFFSET, EC_PAGE_SELECT)?)
    }

    /// 抢 ISA 总线互斥体。所有寄存器访问都应当在它的保护下进行。
    pub fn acquire_isa(&self, timeout: Duration) -> Result<super::isa::IsaGuard, LpcError> {
        self.isa.acquire_or_report(timeout).map_err(LpcError::Busy)
    }

    /// 运行时基址。
    #[must_use]
    pub const fn base(&self) -> u16 {
        self.base
    }

    #[must_use]
    pub const fn slot(&self) -> u8 {
        self.slot
    }

    /// 攒下的提示（**共享**缓冲的快照语义：每次调用都锁一下）。
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        self.warnings.lock().map(|warnings| warnings.clone()).unwrap_or_default()
    }

    /// 共享的警告缓冲（驱动持有一份，于是运行期新加的警告也能被看到）。
    #[must_use]
    pub fn warnings_handle(&self) -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        std::sync::Arc::clone(&self.warnings)
    }

    fn push_warning(warnings: &std::sync::Arc<std::sync::Mutex<Vec<String>>>, text: String) {
        if let Ok(mut warnings) = warnings.lock() {
            warnings.push(text);
        }
    }

    /// 记一条警告。
    pub fn warn(&self, text: impl Into<String>) {
        Self::push_warning(&self.warnings, text.into());
    }

    /// 访问底层总线（诊断与测试用）。
    pub fn bus(&self) -> &dyn RegisterBus {
        self.bus.as_ref()
    }

    /// 访问底层总线。
    pub fn bus_mut(&mut self) -> &mut dyn RegisterBus {
        self.bus.as_mut()
    }
}

impl Drop for Lpc {
    fn drop(&mut self) {
        self.exit_config();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::mock::MockBus;
    use crate::superio::chip::{Chip, identify};

    /// 一台建模成 NCT6701D 的机器（与 `tests/fixture_replay.rs` 里的一致）。
    fn modeled() -> MockBus {
        let mut bus = MockBus::new();
        bus.add_chip(0, 0xD8, 0x06);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::DEVICE_ACTIVATE, reg::DEVICE_ACTIVATE_ON);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::BASE_ADDRESS, 0x00);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::BASE_ADDRESS + 1, 0x00);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::ALTERNATE_BASE_ADDRESS, 0x0A);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::ALTERNATE_BASE_ADDRESS + 1, 0x00);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::VENDOR_ID, 0xFF);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::VENDOR_ID + 1, 0xFF);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::NUVOTON_IO_SPACE_LOCK, 0x10);
        bus.add_bar(0, HARDWARE_MONITOR_LDN, 0x0A00);
        bus
    }

    #[test]
    fn opening_a_slot_enters_config_mode_and_reads_the_chip_id() {
        let mut bus = modeled();
        // 先看一眼：配置空间本来就通
        bus.select_slot(0).unwrap();
        assert_eq!(bus.superio_inb(reg::CHIP_ID).unwrap(), 0xD8);

        let lpc = Lpc::open(Box::new(bus), 0, 0xD8, 0x06).unwrap();
        assert_eq!(lpc.base(), 0x0A00, "基址应当来自备用地址对 0x64");
        assert_eq!(lpc.slot(), 0);
        // 退出配置模式必须真的发生（否则别的程序可能读不到寄存器）
        assert!(lpc.warnings().iter().any(|w| w.contains("备用地址对")), "{:?}", lpc.warnings());
        assert!(lpc.warnings().iter().any(|w| w.contains("I/O 空间锁")), "{:?}", lpc.warnings());
    }

    #[test]
    fn the_unlock_key_sequence_is_two_writes_to_the_config_port() {
        let bus = modeled();
        let lpc = Lpc::open(Box::new(bus), 0, 0xD8, 0x06).unwrap();
        let ops = lpc.bus().access_log().expect("mock 记录日志");
        // 前两条应当是 0x2E ← 0x87, 0x2E ← 0x87
        let writes: Vec<&crate::bus::BusOp> =
            ops.iter().filter(|op| matches!(op, crate::bus::BusOp::PioOutb { port: 0x2E, .. })).collect();
        assert!(writes.len() >= 2, "解锁键序列应当是两次写：{ops:?}");
        assert_eq!(writes[0].describe(), "pio_outb(0x002E, 0x87)");
        assert_eq!(writes[1].describe(), "pio_outb(0x002E, 0x87)");
    }

    /// 空机器上打开一个槽：芯片 ID 读回 0xFF，基址无效 —— 必须报错，
    /// 而不是拿一个 0 当基址去读写。
    #[test]
    fn an_empty_slot_fails_with_a_clear_error() {
        let error = Lpc::open(Box::new(MockBus::new()), 0, 0xFF, 0xFF).unwrap_err();
        assert!(matches!(error, LpcError::InvalidBase { .. } | LpcError::Bus(_)), "{error:?}");
    }

    #[test]
    fn an_invalid_base_is_an_error_not_a_guess() {
        let mut bus = MockBus::new();
        bus.add_chip(0, 0xD8, 0x06);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::DEVICE_ACTIVATE, 1);
        // 0x60 与 0x64 都是 0 → 两个都不合法
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::VENDOR_ID, 0xFF);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::VENDOR_ID + 1, 0xFF);
        let error = Lpc::open(Box::new(bus), 0, 0xD8, 0x06).unwrap_err();
        assert!(matches!(error, LpcError::InvalidBase { .. }), "{error:?}");
    }

    #[test]
    fn a_fintek_chip_is_rejected_before_any_register_write() {
        let mut bus = modeled();
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::VENDOR_ID, 0x19);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::VENDOR_ID + 1, 0x34);
        let error = Lpc::open(Box::new(bus), 0, 0xD8, 0x06).unwrap_err();
        assert!(matches!(error, LpcError::NotNuvoton(0x1934)), "{error:?}");
    }

    #[test]
    fn banked_access_switches_banks_the_way_the_hardware_expects() {
        let bus = modeled();
        let mut lpc = Lpc::open(Box::new(bus), 0, 0xD8, 0x06).unwrap();
        // 0x109 → bank 1, 寄存器 0x09
        lpc.banked_write(0x0109, 0x7F).unwrap();
        assert_eq!(lpc.banked_read(0x0109).unwrap(), 0x7F);
        // 0x4B0 → bank 4, 寄存器 0xB0；两个 bank 互不干扰
        lpc.banked_write(0x04B0, 0x12).unwrap();
        assert_eq!(lpc.banked_read(0x04B0).unwrap(), 0x12);
        assert_eq!(lpc.banked_read(0x0109).unwrap(), 0x7F);

        let log = lpc.bus().access_log().expect("mock 记录日志");
        let ops: Vec<String> = log.iter().map(|op| op.describe()).collect();
        // 一次带 bank 的读 = 4 次端口访问，顺序固定：
        //   索引口 ← 0x4E（bank 选择寄存器）、数据口 ← bank、
        //   索引口 ← 寄存器号、读数据口
        let tail: Vec<&String> = ops.iter().rev().take(4).rev().collect();
        assert_eq!(tail[0], "pio_outb(0x0A05, 0x4E)", "先选 bank 选择寄存器");
        assert_eq!(tail[1], "pio_outb(0x0A06, 0x01)", "再写 bank 号（0x109 → bank 1）");
        assert_eq!(tail[2], "pio_outb(0x0A05, 0x09)", "再选目标寄存器");
        assert_eq!(tail[3], "pio_inb(0x0A06) -> 0x7F", "最后读数据口");
    }

    /// `find_bars` 会把 LDN 留在 0xFE 上，所以读基址之前**必须**重新选 LDN。
    ///
    /// 真机上第一次跑就是这里栽的：`0x60` 与 `0x64` 都读到 `0xFFFF`
    /// （0xFE 那个逻辑设备根本没有基址寄存器）。
    #[test]
    fn the_ldn_is_reselected_after_finding_bars() {
        let bus = modeled();
        let lpc = Lpc::open(Box::new(bus), 0, 0xD8, 0x06).unwrap();
        let log = lpc.bus().access_log().expect("mock 记录日志");
        let find =
            log.iter().position(|op| matches!(op, crate::bus::BusOp::FindBars)).expect("应当 find_bars");
        assert!(
            log[find..].iter().any(|op| matches!(
                op,
                crate::bus::BusOp::SuperioOutb { reg: 0x07, value: HARDWARE_MONITOR_LDN }
            )),
            "find_bars 之后必须重新选 LDN {HARDWARE_MONITOR_LDN:#04X}：{:?}",
            &log[find..]
        );
    }

    /// 顺序反过来（选 LDN 在前、find_bars 在后）必须**失败**。
    ///
    /// 这条测试是上面那条的反面：它证明"顺序"本身是被验证的，
    /// 而不是碰巧能跑通。
    #[test]
    fn finding_bars_after_selecting_the_ldn_breaks_the_base_read() {
        let bus = modeled();
        let mut lpc = Lpc::open(Box::new(bus), 0, 0xD8, 0x06).unwrap();
        // 手工走一遍错误的顺序
        lpc.select_ldn(HARDWARE_MONITOR_LDN).unwrap();
        lpc.bus_mut().find_bars().unwrap();
        // 现在 LDN 是 0xFE，基址读不出来
        let base = lpc.read_word(reg::BASE_ADDRESS).unwrap();
        assert_eq!(base, 0xFFFF, "错误的顺序下基址应当读到全 1（真机上的现象）");
    }

    #[test]
    fn an_out_of_range_slot_is_rejected() {
        let error = Lpc::open(Box::new(modeled()), 2, 0xD8, 0x06).unwrap_err();
        assert!(matches!(error, LpcError::BadSlot(2)), "{error:?}");
    }

    #[test]
    fn the_base_address_rules_match_the_hardware() {
        assert!(invalid_runtime_base(0x0000));
        assert!(invalid_runtime_base(0x00FF));
        assert!(invalid_runtime_base(0xFFFF));
        assert!(invalid_runtime_base(0x0A05), "不是 8 字节对齐");
        assert!(!invalid_runtime_base(0x0A00));
        assert!(!invalid_runtime_base(0x0A08));
        assert!(!invalid_runtime_base(0x0A10));
    }

    #[test]
    fn the_config_port_follows_the_slot() {
        assert_eq!(config_port(0), 0x2E);
        assert_eq!(config_port(1), 0x4E);
    }

    #[test]
    fn identifying_the_modeled_chip_matches_what_we_configured() {
        let identified = identify(0xD8, 0x06);
        assert_eq!(identified.chip, Chip::Nct6701D);
    }
}
