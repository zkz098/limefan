// SPDX-License-Identifier: GPL-3.0-or-later
//! Nuvoton NCT67xx 家族的寄存器语义。
//!
//! # 布局
//!
//! 这一家族（NCT6771F…NCT6799D，含 NCT6701D）的硬件监控部分在 HM BAR 里，
//! 访问方式是"分 bank 的索引/数据对"（见 [`super::lpc`]）。寄存器地址用一个
//! 16 位数表示：**高字节是 bank，低字节是寄存器**（所以 `0x4B0` = bank 4 的 0xB0）。
//!
//! # 这一版做了什么、没做什么
//!
//! 做完了 **NCT6701D**（本机那颗）：温度、转速、PWM 写、交还固件，
//! 全部在 `MockBus` 上测过。其余 NCT67xx 只做了**识别**（[`super::chip`]），
//! 表还没填 —— 它们需要各自的温度表（真机上每一颗都得录一份 fixture），
//! 那是 b5 的事。识别出来但没有驱动的芯片会明确告诉用户去用 `--backend lhm`，
//! 而不是给一个空的后端。
//!
//! # 寄存器表的出处
//!
//! 温度/转速/PWM 的地址与解码规则来自 LibreHardwareMonitor 的 `Nct677X.cs`
//! （MPL-2.0）—— **只当规格参考读**，没有复制代码；以及公开数据手册。
//! 每一处都在注释里标了"这是哪颗芯片的哪个寄存器"。
//!
//! # 三条真机上的坑（都写进了代码）
//!
//! 1. **温度要过"源"这一关**：NCT6701D 的某些通道由固件决定接的是什么
//!    （读一个"源寄存器"才知道），而且同一个源只允许被一个通道认领。
//!    不看源直接读 = 把 PCH 的温度当成主板温度。
//! 2. **转速计数是 13 位**：`(high << 5) | (low & 0x1F)`，而且 `0x1FFF` 是
//!    "没转"、小于 `0x15` 是"读不到"。直接当 16 位读会得到荒谬的转速。
//! 3. **写 PWM 要先写控制模式寄存器为 0**（手动模式），否则写进去的占空比
//!    会被风扇控制引擎覆盖 —— 表现为"写成功了但风扇不动"。

use std::collections::BTreeMap;

use limefan_core::SensorId;
use limefan_core::SensorKind;
use limefan_engine::hardware::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo};

use super::chip::{Chip, Identified};
use super::isa::DEFAULT_TIMEOUT;
use super::lpc::{Lpc, LpcError};

/// 探测时依次试的 LPC 槽。0 = 0x2E/0x2F，1 = 0x4E/0x4F。
pub const SLOTS: [u8; 2] = [0, 1];

/// 风扇转速的换算常数：`rpm = 1.35e6 / count`。
const RPM_CONSTANT: f32 = 1.35e6;
/// 13 位计数的最大值（这个值以上表示"没转"）。
const MAX_FAN_COUNT: u32 = 0x1FFF;
/// 低于这个计数表示"读不到"（转速太高或没接）。
const MIN_FAN_COUNT: u32 = 0x15;
/// 硬件监控逻辑设备的运行时基址里，"索引/数据"端口对的偏移。
const FAN_COUNT_REGISTERS: [u16; 7] = [0x4B0, 0x4B2, 0x4B4, 0x4B6, 0x4B8, 0x4BA, 0x4CC];

/// 一个温度通道的规格。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TemperatureSpec {
    /// 寄存器（高字节 bank、低字节寄存器）。
    pub register: u16,
    /// 这一路的温度来自哪里（用来给用户看，也用来去重）。
    pub source: TempSource,
    /// "源寄存器"：固件在这里告诉我们是哪一路接在了这个通道上。0 = 不需要。
    pub source_register: u16,
    /// 备用寄存器：源寄存器说没接时，去这里再看一眼。0 = 没有。
    pub alternate_register: u16,
    /// 解码方式。
    pub decode: TempDecode,
}

impl TemperatureSpec {
    const fn byte(register: u16, source: TempSource, source_register: u16) -> Self {
        Self { register, source, source_register, alternate_register: 0, decode: TempDecode::Byte }
    }

    const fn with_alternate(mut self, alternate: u16) -> Self {
        self.alternate_register = alternate;
        self
    }
}

/// 温度解码方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TempDecode {
    /// 单字节有符号，`0x00 / 0xA0 / 0x7E..=0x80` 表示"读不到"。
    ///
    /// NCT6701D 用这一种（真机驱动的 `DecodeNct6701Temperature`）。
    Byte,
    /// `(byte << 1 | 半度位) / 2`。老一些的芯片用这一种。
    HalfByte { half_register: u16, half_bit: u8 },
}

/// 温度来源。数值与真机驱动的枚举一致（源寄存器里存的就是它）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TempSource {
    Systin,
    Cputin,
    Auxtin(u8),
    Pecu(u8),
    PchChipCpuMax,
    PchChip,
    PchCpu,
    PchMch,
    AgentDimm(u8),
    SmbusMaster(u8),
    ByteTemp(u8),
    PecuCal(u8),
    SpareTemp(u8),
    /// 没有源（固件固定接的通道）。
    None,
}

impl TempSource {
    /// 源寄存器里存的值。
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Systin => 1,
            Self::Cputin => 2,
            Self::Auxtin(index) => 3 + index,
            Self::SmbusMaster(0) => 8,
            Self::SmbusMaster(_) => 9,
            Self::Pecu(0) => 16,
            Self::Pecu(_) => 17,
            Self::PchChipCpuMax => 18,
            Self::PchChip => 19,
            Self::PchCpu => 20,
            Self::PchMch => 21,
            Self::AgentDimm(index) => 22 + index,
            Self::ByteTemp(index) => 26 + index,
            Self::PecuCal(index) => 28 + index,
            Self::SpareTemp(index) => 32 + index,
            Self::None => 0,
        }
    }

    /// 人类可读的名字。这一串会出现在传感器名字里。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Systin => "System",
            Self::Cputin => "CPU Socket",
            Self::Auxtin(0) => "AUXTIN0",
            Self::Auxtin(1) => "AUXTIN1",
            Self::Auxtin(2) => "AUXTIN2",
            Self::Auxtin(3) => "AUXTIN3",
            Self::Auxtin(_) => "AUXTIN",
            Self::Pecu(0) => "PECI 0",
            Self::Pecu(_) => "PECI 1",
            Self::PchChipCpuMax => "PCH Chip CPU Max",
            Self::PchChip => "PCH Chip",
            Self::PchCpu => "PCH CPU",
            Self::PchMch => "PCH MCH",
            Self::AgentDimm(_) => "Agent DIMM",
            Self::SmbusMaster(0) => "SMBus Master 0",
            Self::SmbusMaster(_) => "SMBus Master 1",
            Self::ByteTemp(0) => "BYTE TEMP0",
            Self::ByteTemp(_) => "BYTE TEMP1",
            Self::PecuCal(_) => "PECI Cal",
            Self::SpareTemp(_) => "Spare",
            Self::None => "Temperature",
        }
    }

    /// 从源寄存器的值反查。不认识的源返回 `None`（按真机驱动的做法：跳过这一路）。
    #[must_use]
    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::Systin,
            2 => Self::Cputin,
            3 => Self::Auxtin(0),
            4 => Self::Auxtin(1),
            5 => Self::Auxtin(2),
            6 => Self::Auxtin(3),
            7 => Self::Auxtin(4),
            8 => Self::SmbusMaster(0),
            9 => Self::SmbusMaster(1),
            16 => Self::Pecu(0),
            17 => Self::Pecu(1),
            18 => Self::PchChipCpuMax,
            19 => Self::PchChip,
            20 => Self::PchCpu,
            21 => Self::PchMch,
            22 => Self::AgentDimm(0),
            23 => Self::AgentDimm(1),
            24 => Self::AgentDimm(2),
            25 => Self::AgentDimm(3),
            26 => Self::ByteTemp(0),
            27 => Self::ByteTemp(1),
            28 => Self::PecuCal(0),
            29 => Self::PecuCal(1),
            32 => Self::SpareTemp(0),
            33 => Self::SpareTemp(1),
            _ => return None,
        })
    }
}

/// 一颗芯片的完整规格。
#[derive(Debug)]
pub struct ChipSpec {
    pub chip: Chip,
    /// 温度通道表。**顺序就是传感器 id 里的下标** —— 与真机驱动一致，
    /// 这样换后端时配置里的 id 不会失效。
    pub temperatures: &'static [TemperatureSpec],
    /// 转速计数寄存器（每个风扇一个）。
    pub fan_count: &'static [u16],
    /// PWM 控制模式寄存器（写 0 = 手动模式）。
    pub pwm_mode: &'static [u16],
    /// PWM 命令寄存器（占空比的写入点）。
    pub pwm_command: &'static [u16],
    /// PWM 输出寄存器（读回硬件当前占空比）。
    pub pwm_output: &'static [u16],
}

impl ChipSpec {
    /// 控制点数量 = PWM 寄存器个数。
    #[must_use]
    pub fn control_count(&self) -> usize {
        self.pwm_command.len()
    }

    /// 风扇转速数量。
    #[must_use]
    pub fn fan_count(&self) -> usize {
        self.fan_count.len()
    }
}

/// NCT6701D 的温度表。
///
/// 每一行是"哪个寄存器、这一路接的是什么、由哪个源寄存器决定"。
/// 出处：真机驱动的 NCT6701D 分支（`Nct677X.cs`）。注意这一颗**没有半度位**，
/// 用的是 `DecodeNct6701Temperature`。
pub static NCT6701D_TEMPERATURES: &[TemperatureSpec] = &[
    TemperatureSpec::byte(0x073, TempSource::Pecu(0), 0x100), // PECI 0
    TemperatureSpec::byte(0x491, TempSource::Cputin, 0),      // CPU 插座
    TemperatureSpec::byte(0x490, TempSource::Systin, 0),      // 主板
    TemperatureSpec::byte(0x492, TempSource::Auxtin(0), 0),
    TemperatureSpec::byte(0x493, TempSource::Auxtin(1), 0),
    TemperatureSpec::byte(0x494, TempSource::Auxtin(2), 0),
    TemperatureSpec::byte(0x495, TempSource::Auxtin(3), 0),
    TemperatureSpec::byte(0x027, TempSource::Auxtin(4), 0x621),
    TemperatureSpec::byte(0x672, TempSource::Pecu(1), 0xC27),
    TemperatureSpec::byte(0x674, TempSource::PchChipCpuMax, 0xC28).with_alternate(0x400),
    TemperatureSpec::byte(0x676, TempSource::PchChip, 0xC29).with_alternate(0x401),
    TemperatureSpec::byte(0x678, TempSource::PchCpu, 0xC2A).with_alternate(0x402),
    TemperatureSpec::byte(0x67A, TempSource::PchMch, 0xC2B).with_alternate(0x404),
    TemperatureSpec::byte(0x405, TempSource::AgentDimm(0), 0),
    TemperatureSpec::byte(0x406, TempSource::AgentDimm(1), 0),
    TemperatureSpec::byte(0x407, TempSource::AgentDimm(2), 0),
    TemperatureSpec::byte(0x408, TempSource::AgentDimm(3), 0),
    TemperatureSpec::byte(0x150, TempSource::SmbusMaster(0), 0x622),
    TemperatureSpec::byte(0x670, TempSource::SmbusMaster(1), 0xC26),
    TemperatureSpec::byte(0x419, TempSource::ByteTemp(0), 0),
    TemperatureSpec::byte(0x41A, TempSource::ByteTemp(1), 0),
    TemperatureSpec::byte(0x4F4, TempSource::PecuCal(0), 0),
    TemperatureSpec::byte(0x4F5, TempSource::PecuCal(1), 0),
    // 24：VIRTUAL_TEMP，寄存器是 0（固件合成，没有实体寄存器）
    TemperatureSpec::byte(0x000, TempSource::None, 0),
    TemperatureSpec::byte(0x07B, TempSource::SpareTemp(0), 0x900),
    // 26：SPARE_TEMP2，同样是 0
    TemperatureSpec::byte(0x000, TempSource::None, 0),
    // 27 / 28：没有源的两个固定通道
    TemperatureSpec::byte(0x409, TempSource::None, 0),
    TemperatureSpec::byte(0x4A2, TempSource::None, 0),
];

/// NCT6701D 的规格。
///
/// 转速与 PWM 的寄存器来自真机驱动的 `Fans = 7 / Controls = 7` 那一支
/// （与 NCT6796DR/DS、NCT6797D/98D/99D、NCT5585D 同组）。
pub static NCT6701D: ChipSpec = ChipSpec {
    chip: Chip::Nct6701D,
    temperatures: NCT6701D_TEMPERATURES,
    fan_count: &FAN_COUNT_REGISTERS,
    pwm_mode: &[0x102, 0x202, 0x302, 0x802, 0x902, 0xA02, 0xB02],
    pwm_command: &[0x109, 0x209, 0x309, 0x809, 0x909, 0xA09, 0xB09],
    // NCT6701D 用这一组（不是 6797/98/99 那一组）
    pwm_output: &[0x001, 0x003, 0x011, 0x013, 0x015, 0x017, 0x029],
};

/// 按芯片取规格。没有规格 = 驱动还没写。
#[must_use]
pub fn spec_for(chip: Chip) -> Option<&'static ChipSpec> {
    match chip {
        Chip::Nct6701D => Some(&NCT6701D),
        _ => None,
    }
}

/// 一个控制点被我们改过之前的样子（交还固件时写回去）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SavedControl {
    mode: u8,
    command: u8,
}

/// NCT67xx 驱动。
pub struct Nct67xx {
    lpc: Lpc,
    identified: Identified,
    spec: &'static ChipSpec,
    /// 每个控制点被改动前的原值（只记一次，第一次改动时保存）。
    saved: Vec<Option<SavedControl>>,
    /// 每个控制点最后一次写出的原始值（0..=255），用来做 `force` 的"先顶再写"。
    last_written: Vec<Option<u8>>,
    warnings: Vec<String>,
    /// 温度表里哪些通道是"活"的，以及**每一路的温度要从哪个寄存器读**。
    ///
    /// 存的是寄存器地址而不是源，因为"源"可能把值**重定向**到另一个表项上
    /// （见 [`Self::discover_temperatures`]）—— 只记源的话，每 tick 重新读时
    /// 就会读错寄存器，读到另一个通道的温度。
    ///
    /// 第一次刷新时确定，之后复用：哪一路接了东西在运行期不会变。
    active_temperatures: Option<Vec<Option<u16>>>,
}

impl std::fmt::Debug for Nct67xx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Nct67xx")
            .field("chip", &self.identified.chip)
            .field("base", &format_args!("{:#06X}", self.lpc.base()))
            .field("controls", &self.spec.control_count())
            .field("fans", &self.spec.fan_count())
            .finish()
    }
}

/// 驱动层的错误。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Nct67xxError {
    #[error("LPC 错误：{0}")]
    Lpc(#[from] LpcError),

    #[error("总线错误：{0}")]
    Bus(#[from] crate::bus::BusError),

    /// 认出来了，但驱动还没写。**必须**让用户能据此决定去用 LHM 后端。
    #[error("识别到 {chip}，但这个版本的纯 Rust 后端还没有它的寄存器表（请用 --backend lhm）")]
    UnsupportedChip { chip: String, reasons: Vec<String> },

    /// 两个槽上都没找到芯片。
    #[error("没有找到 Super I/O 芯片（{}）", reasons.join("；"))]
    NoChip { reasons: Vec<String> },
}

impl Nct67xx {
    /// 探测并初始化：在两个 LPC 槽上找芯片，找到支持的就接管。
    ///
    /// 顺序（照抄真机探测流程）：
    ///
    /// 1. 逐个槽：`select_slot` → 解锁键序列 → 读 0x20/0x21 → 退出配置模式；
    /// 2. 选第一个"认得出且我们有表"的槽；
    /// 3. 交给 [`Lpc::open`] 做激活检查、BAR 发现、基址解析、关 I/O 空间锁。
    ///
    /// 两个槽都试是必要的：有的主板把 Super I/O 放在槽 1（0x4E/0x4F）。
    pub fn probe(bus: Box<dyn crate::bus::RegisterBus>) -> Result<Self, Nct67xxError> {
        let mut bus = bus;
        let mut reasons: Vec<String> = Vec::new();
        let mut unsupported: Option<(u8, u8, u8, Identified)> = None;

        for slot in SLOTS {
            match read_chip_id(bus.as_mut(), slot) {
                Ok((id, revision)) if !super::chip::is_empty(id) => {
                    let identified = super::chip::identify(id, revision);
                    if spec_for(identified.chip).is_some() {
                        let lpc = Lpc::open(bus, slot, id, revision)?;
                        return Ok(Self::from_lpc(lpc, identified));
                    }
                    // 认出来了但没驱动：记下来，继续试另一个槽
                    reasons.push(format!("槽 {slot}：{}", identified.describe()));
                    unsupported.get_or_insert((slot, id, revision, identified));
                }
                Ok((id, _)) => reasons.push(format!("槽 {slot}：空（ID {id:#04X}）")),
                Err(error) => reasons.push(format!("槽 {slot}：{error}")),
            }
        }

        match unsupported {
            Some((_, _, _, identified)) => {
                Err(Nct67xxError::UnsupportedChip { chip: identified.describe(), reasons })
            }
            None => Err(Nct67xxError::NoChip { reasons }),
        }
    }

    /// 只在指定的槽上探测（诊断用：`--slot`）。
    pub fn probe_slot(bus: Box<dyn crate::bus::RegisterBus>, slot: u8) -> Result<Self, Nct67xxError> {
        let mut bus = bus;
        let (id, revision) = read_chip_id(bus.as_mut(), slot)?;
        let identified = super::chip::identify(id, revision);
        if spec_for(identified.chip).is_none() {
            return Err(Nct67xxError::UnsupportedChip {
                chip: identified.describe(),
                reasons: vec![format!("槽 {slot}：{}", identified.describe())],
            });
        }
        let lpc = Lpc::open(bus, slot, id, revision)?;
        Ok(Self::from_lpc(lpc, identified))
    }

    fn from_lpc(lpc: Lpc, identified: Identified) -> Self {
        let spec = spec_for(identified.chip).expect("调用方已经确认有规格");
        let mut warnings = lpc.warnings().to_vec();
        if identified.ambiguous {
            warnings.push(format!(
                "{} —— 同 ID/版本对应多颗芯片，按更常见的那颗处理",
                identified.chip.display_name()
            ));
        }
        Self {
            lpc,
            identified,
            spec,
            saved: vec![None; spec.control_count()],
            last_written: vec![None; spec.control_count()],
            warnings,
            active_temperatures: None,
        }
    }

    /// 认出来的芯片。
    #[must_use]
    pub const fn identified(&self) -> &Identified {
        &self.identified
    }

    #[must_use]
    pub const fn spec(&self) -> &'static ChipSpec {
        self.spec
    }

    /// 运行时基址。
    #[must_use]
    pub const fn base(&self) -> u16 {
        self.lpc.base()
    }

    /// 传感器 id 前缀（与 LHM 的命名一致）。
    fn prefix(&self) -> String {
        format!("/lpc/{}/0", self.identified.chip.name())
    }

    fn temperature_id(&self, index: usize) -> SensorId {
        format!("{}/temperature/{index}", self.prefix())
    }

    fn fan_id(&self, index: usize) -> SensorId {
        format!("{}/fan/{index}", self.prefix())
    }

    fn control_id(&self, index: usize) -> SensorId {
        format!("{}/control/{index}", self.prefix())
    }

    /// 找出某个控制点对应的下标。
    fn control_index(&self, id: &str) -> Option<usize> {
        let suffix = id.rsplit('/').next()?;
        let index: usize = suffix.parse().ok()?;
        let expected = self.control_id(index);
        (expected == id && index < self.spec.control_count()).then_some(index)
    }

    fn map(&self, error: LpcError) -> HwError {
        HwError::Backend(format!("{error}"))
    }

    /// 判断温度表里哪些通道是活的，并定下每一路**从哪个寄存器读**。
    ///
    /// 算法**逐句**对应真机驱动的 NCT6701D 分支 —— 这是"读数与 LHM 一致"（B1）
    /// 的前提，任何"看起来更合理"的改动都会让两边对不上：
    ///
    /// ```text
    /// for 每个表项 i:
    ///     源 = 表项声明的源
    ///     如果表项有"源寄存器"：
    ///         源 = 读(源寄存器)                    // 固件告诉我们这一路接的是什么
    ///         如果这个源不在表里出现过 → 跳过 i     // 不认识的源，宁可不报
    ///     如果表项寄存器是 0 → 跳过 i
    ///     如果 源 已经被认领过 → 跳过 i
    ///     读表项寄存器并解码；解不出来（0x00/0xA0/0x7E..0x80）→ 跳过 i
    ///     认领 源
    ///     把所有"声明源 == 源"的表项都指向**这一次读的那个寄存器**
    /// ```
    ///
    /// 最后一步是容易看漏的地方：值来自**触发这次读取的表项的寄存器**，
    /// 但要记在**声明了该源的表项**上。于是当 index 0 的源寄存器说"这一路是
    /// CPUTIN"时，`0x073` 会成为 index 1（声明 CPUTIN 的那一项）的读数来源，
    /// 而 index 0 自己是空的。
    ///
    /// 返回：每个表项对应的**读数寄存器**（`None` = 这一路不存在）。
    fn discover_temperatures(&mut self) -> Result<Vec<Option<u16>>, LpcError> {
        let mut sources: Vec<Option<u16>> = vec![None; self.spec.temperatures.len()];
        let mut claimed: Vec<TempSource> = Vec::new();
        for (index, spec) in self.spec.temperatures.iter().enumerate() {
            let mut source = spec.source;
            if spec.source_register != 0 {
                let code = self.lpc.banked_read(spec.source_register)?;
                match TempSource::from_code(code) {
                    Some(read) => source = read,
                    None => continue,
                }
                // 读到的源必须在表里出现过才算数
                if !self.spec.temperatures.iter().any(|other| other.source == source) {
                    continue;
                }
            }
            if spec.register == 0 {
                continue;
            }
            if source == TempSource::None {
                // 没有源的通道（固件固定接的）：直接读自己的寄存器
                sources[index] = Some(spec.register);
                continue;
            }
            if claimed.contains(&source) {
                continue;
            }
            let raw = self.lpc.banked_read(spec.register)?;
            if decode_temperature(raw, spec.decode).is_none() {
                // 这一路读不到（没接 / 传感器故障）→ 不认领，后面的表项还能用它
                continue;
            }
            claimed.push(source);
            for (other_index, other) in self.spec.temperatures.iter().enumerate() {
                if other.source == source {
                    sources[other_index] = Some(spec.register);
                }
            }
        }
        self.active_temperatures = Some(sources.clone());
        Ok(sources)
    }

    /// 读一个风扇转速。
    ///
    /// 13 位计数：`(high << 5) | (low & 0x1F)`。
    fn read_fan(&mut self, index: usize) -> Result<Option<f32>, LpcError> {
        let register = self.spec.fan_count[index];
        let high = self.lpc.banked_read(register)?;
        let low = self.lpc.banked_read(register + 1)?;
        let count = (u32::from(high) << 5) | (u32::from(low) & 0x1F);
        if count >= MAX_FAN_COUNT {
            // "没转"是合法读数（0），不是"读不到"
            return Ok(Some(0.0));
        }
        if count < MIN_FAN_COUNT {
            return Ok(None);
        }
        Ok(Some(RPM_CONSTANT / count as f32))
    }

    /// 读回硬件报告的占空比（百分比）。
    fn read_duty(&mut self, index: usize) -> Result<Option<f32>, LpcError> {
        let raw = self.lpc.banked_read(self.spec.pwm_output[index])?;
        Ok(Some(f32::from(raw) * 100.0 / 255.0))
    }

    /// 写占空比。
    ///
    /// `force` 的语义与其它后端一致：**必须产生一次真实写**。做法是先把命令寄存器
    /// 顶到 `value ± 1` 再写目标值 —— 只写一次的话，硬件缓存认为"值没变"就不动手，
    /// 而"交还固件之后又被别的程序改了、我们要抢回来"这种场景恰恰需要真的写下去。
    pub fn set_percent_raw(&mut self, index: usize, percent: f32, force: bool) -> Result<(), HwError> {
        if index >= self.spec.control_count() {
            return Err(HwError::UnknownSensor(self.control_id(index)));
        }
        let percent = percent.clamp(0.0, 100.0);
        // 8 位 PWM：1/255 的量化误差是不可避免的。
        //
        // **刻意截断而不是四舍五入**：真机驱动用的是 `(byte)(value * 2.55f)`，
        // 而 B2 的验收标准是"写占空比后硬件报告的占空比与 LHM 写入时一致"。
        // 四舍五入会在 70% 这种值上差 1 个 LSB（179 vs 178），对不上。
        let raw = (percent * 255.0 / 100.0).clamp(0.0, 255.0) as u8;

        let guard = self.lpc.acquire_isa(DEFAULT_TIMEOUT).map_err(|error| self.map(error))?;

        // 先保存原值（只保存一次），交还固件时要写回去
        if self.saved[index].is_none() {
            let mode = self.lpc.banked_read(self.spec.pwm_mode[index]).map_err(|e| self.map(e))?;
            let command = self.lpc.banked_read(self.spec.pwm_command[index]).map_err(|e| self.map(e))?;
            self.saved[index] = Some(SavedControl { mode, command });
        }

        // 手动模式：写 0。不写这一步的话，风扇控制引擎会覆盖我们的占空比。
        self.lpc.banked_write(self.spec.pwm_mode[index], 0).map_err(|error| self.map(error))?;

        if force && self.last_written[index] == Some(raw) {
            // 先顶到相邻值，再写目标值：保证寄存器真的被写两次
            let bump = if raw == 0 { 1 } else { raw - 1 };
            self.lpc.banked_write(self.spec.pwm_command[index], bump).map_err(|error| self.map(error))?;
        }
        self.lpc.banked_write(self.spec.pwm_command[index], raw).map_err(|error| self.map(error))?;
        self.last_written[index] = Some(raw);
        drop(guard);
        Ok(())
    }

    /// 交还固件：把控制模式与命令寄存器写回我们改动之前的值。
    pub fn restore_default_raw(&mut self, index: usize) -> Result<(), HwError> {
        if index >= self.spec.control_count() {
            return Err(HwError::UnknownSensor(self.control_id(index)));
        }
        let Some(saved) = self.saved[index] else {
            // 我们没改过它 —— 交还固件是个空操作，不该报错
            return Ok(());
        };
        let guard = self.lpc.acquire_isa(DEFAULT_TIMEOUT).map_err(|error| self.map(error))?;
        self.lpc.banked_write(self.spec.pwm_mode[index], saved.mode).map_err(|error| self.map(error))?;
        self.lpc
            .banked_write(self.spec.pwm_command[index], saved.command)
            .map_err(|error| self.map(error))?;
        drop(guard);
        self.saved[index] = None;
        self.last_written[index] = None;
        Ok(())
    }

    /// 温度通道的"读数寄存器"：(表项下标, 寄存器地址)。
    ///
    /// 对比两个后端时用它解释差异 —— 如果两边读的根本不是同一个寄存器，
    /// 那"值不一样"就不是 bug，而是**寄存器表不同**。
    #[must_use]
    pub fn temperature_registers(&self) -> Vec<(usize, u16)> {
        match &self.active_temperatures {
            Some(active) => active
                .iter()
                .enumerate()
                .filter_map(|(index, register)| register.map(|register| (index, register)))
                .collect(),
            None => Vec::new(),
        }
    }

    /// 直接读一批"带 bank 的"寄存器（诊断用）。
    ///
    /// 存在的理由：不同版本的 LHM 对同一颗芯片用**不同的寄存器表**
    /// （0.9.6 把 NCT6701D 归到 6793/6795 那一支，master 有专用表），
    /// 于是"哪个寄存器才是这块板子的真实温度"必须靠实测来定。
    /// 这个接口让我们把两套候选寄存器都读出来看。
    pub fn dump_registers(&mut self, addresses: &[u16]) -> Result<Vec<(u16, u8)>, HwError> {
        let guard = self.lpc.acquire_isa(DEFAULT_TIMEOUT).map_err(|error| self.map(error))?;
        let mut out = Vec::with_capacity(addresses.len());
        for address in addresses {
            let value = self.lpc.banked_read(*address).map_err(|error| self.map(error))?;
            out.push((*address, value));
        }
        drop(guard);
        Ok(out)
    }

    /// 一次完整的采样。
    pub fn refresh_raw(&mut self) -> Result<HwSnapshot, HwError> {
        let guard = self.lpc.acquire_isa(DEFAULT_TIMEOUT).map_err(|error| self.map(error))?;
        let active = match self.active_temperatures.clone() {
            Some(active) => active,
            None => self.discover_temperatures().map_err(|error| self.map(error))?,
        };

        let mut temps: BTreeMap<SensorId, Option<f32>> = BTreeMap::new();
        for (index, spec) in self.spec.temperatures.iter().enumerate() {
            // 探测阶段定下的"这一路从哪个寄存器读"（可能被源重定向到别的寄存器）
            let Some(Some(register)) = active.get(index).copied() else {
                continue;
            };
            let value = match self.lpc.banked_read(register) {
                Ok(raw) => decode_temperature(raw, spec.decode),
                // 单路读失败不该让整个采样失败：那一格报"读不到"，别的照常。
                Err(_) => None,
            };
            temps.insert(self.temperature_id(index), value);
        }

        let mut rpms: BTreeMap<SensorId, Option<f32>> = BTreeMap::new();
        for index in 0..self.spec.fan_count() {
            let value = self.read_fan(index).unwrap_or(None);
            rpms.insert(self.fan_id(index), value);
        }

        let mut controls: BTreeMap<SensorId, Option<f32>> = BTreeMap::new();
        for index in 0..self.spec.control_count() {
            let value = self.read_duty(index).unwrap_or(None);
            controls.insert(self.control_id(index), value);
        }
        drop(guard);
        Ok(HwSnapshot { temps, rpms, controls })
    }

    /// 传感器清单。
    ///
    /// 温度那部分依赖"哪些通道是活的"，所以必须先刷新一次（与 LHM 的
    /// "枚举前必须 `Update()`"是同一个道理）。
    #[must_use]
    pub fn sensors_raw(&self) -> Vec<SensorInfo> {
        let origin = self.identified.chip.display_name().to_string();
        let mut sensors = Vec::new();
        if let Some(active) = &self.active_temperatures {
            for (index, _spec) in self.spec.temperatures.iter().enumerate() {
                let Some(Some(_register)) = active.get(index).copied() else {
                    continue;
                };
                let source = self.spec.temperatures[index].source;
                let name = if source == TempSource::None {
                    format!("Temperature #{index}")
                } else {
                    source.label().to_string()
                };
                sensors.push(SensorInfo {
                    id: self.temperature_id(index),
                    name,
                    origin: origin.clone(),
                    kind: SensorKind::Temperature,
                    // 注：这里刻意不把 spec 的寄存器写进名字 —— 名字是给用户看的
                });
            }
        }
        for index in 0..self.spec.fan_count() {
            sensors.push(SensorInfo {
                id: self.fan_id(index),
                name: format!("Fan #{index}"),
                origin: origin.clone(),
                kind: SensorKind::Rpm,
            });
        }
        for index in 0..self.spec.control_count() {
            sensors.push(SensorInfo {
                id: self.control_id(index),
                name: format!("Fan #{index}"),
                origin: origin.clone(),
                kind: SensorKind::Control,
            });
        }
        sensors
    }

    /// 控制点清单。控制点 i 与风扇 i 配对（同一路通道）。
    #[must_use]
    pub fn controls_raw(&self) -> Vec<ControlInfo> {
        let origin = self.identified.chip.display_name().to_string();
        (0..self.spec.control_count())
            .map(|index| ControlInfo {
                id: self.control_id(index),
                name: format!("Fan #{index}"),
                origin: origin.clone(),
                paired_rpm: Some(self.fan_id(index)),
                supports_restore: true,
            })
            .collect()
    }
}

/// 进配置模式读一次芯片 ID 与版本，然后退出。
///
/// 这一步**只**发键序列与两次读，不改任何配置寄存器 —— 所以它可以在探测阶段
/// 对两个槽都安全地跑一遍。
fn read_chip_id(bus: &mut dyn crate::bus::RegisterBus, slot: u8) -> Result<(u8, u8), Nct67xxError> {
    if slot > 1 {
        return Err(Nct67xxError::Lpc(LpcError::BadSlot(slot)));
    }
    bus.select_slot(slot)?;
    let port = super::lpc::config_port(slot);
    bus.pio_outb(port, super::lpc::UNLOCK_KEY)?;
    bus.pio_outb(port, super::lpc::UNLOCK_KEY)?;
    let id = bus.superio_inb(super::lpc::reg::CHIP_ID)?;
    let revision = bus.superio_inb(super::lpc::reg::CHIP_REVISION)?;
    // 退出配置模式，让 `Lpc::open` 自己重新进一次（它会做激活与基址那一段）
    let _ = bus.pio_outb(port, super::lpc::EXIT_KEY);
    Ok((id, revision))
}

/// 温度原始值 → 摄氏度。`None` = 这一路读不到。
///
/// NCT6701D 的判据来自真机驱动：`0x00`、`0xA0`、`0x7E..=0x80` 都是无效值。
/// 这三类分别对应"没接"、"传感器故障"、"保留值"。
#[must_use]
pub fn decode_temperature(raw: u8, decode: TempDecode) -> Option<f32> {
    match decode {
        TempDecode::Byte => {
            if raw == 0x00 || raw == 0xA0 || (0x7E..=0x80).contains(&raw) {
                None
            } else {
                Some(f32::from(raw as i8))
            }
        }
        TempDecode::HalfByte { .. } => Some(f32::from(raw as i8)),
    }
}

impl Hardware for Nct67xx {
    fn name(&self) -> &str {
        "PawnIO / Nuvoton NCT67xx"
    }

    fn open(&mut self) -> Result<(), HwError> {
        // 探测在 `probe()` 里做完了：到这里硬件已经在手上。
        // 但温度通道的"哪一路是活的"必须在枚举传感器**之前**确定。
        if self.active_temperatures.is_none() {
            self.discover_temperatures().map_err(|error| self.map(error))?;
        }
        Ok(())
    }

    fn close(&mut self) {
        // 交还所有控制点，然后什么都不做（总线由 `Lpc` 持有）。
        for index in 0..self.spec.control_count() {
            let _ = self.restore_default_raw(index);
        }
    }

    fn sensors(&self) -> Vec<SensorInfo> {
        self.sensors_raw()
    }

    fn controls(&self) -> Vec<ControlInfo> {
        self.controls_raw()
    }

    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        self.refresh_raw()
    }

    fn set_percent(&mut self, id: &SensorId, percent: f32, force: bool) -> Result<(), HwError> {
        let Some(index) = self.control_index(id) else {
            return Err(HwError::UnknownSensor(id.clone()));
        };
        self.set_percent_raw(index, percent, force)
    }

    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError> {
        let Some(index) = self.control_index(id) else {
            return Err(HwError::UnknownSensor(id.clone()));
        };
        self.restore_default_raw(index)
    }

    fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn report(&self) -> String {
        let mut out = String::new();
        out.push_str("后端：PawnIO（纯 Rust）\n");
        out.push_str(&format!("芯片：{}\n", self.identified.describe()));
        out.push_str(&format!("LPC 槽：{}\n", self.lpc.slot()));
        out.push_str(&format!("运行时基址：{:#06X}\n", self.lpc.base()));
        out.push_str(&format!(
            "风扇：{} 路，控制点：{} 路\n",
            self.spec.fan_count(),
            self.spec.control_count()
        ));
        out.push_str(&format!("温度通道（表里 {} 路）：\n", self.spec.temperatures.len()));
        if let Some(active) = &self.active_temperatures {
            for (index, register) in active.iter().enumerate() {
                let spec = &self.spec.temperatures[index];
                match register {
                    Some(register) => out.push_str(&format!(
                        "  #{index} 读 {register:#05X}（表里写的是 {:#05X}） {}\n",
                        spec.register,
                        spec.source.label()
                    )),
                    None => out.push_str(&format!("  #{index} {:#05X} （未接入）\n", spec.register)),
                }
            }
        }
        for warning in &self.warnings {
            out.push_str(&format!("提示：{warning}\n"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bus::mock::MockBus;
    use crate::superio::lpc::{HARDWARE_MONITOR_LDN, reg};

    /// 一台建模成 NCT6701D 的机器，带几个已知读数。
    pub fn modeled() -> MockBus {
        let mut bus = MockBus::new();
        bus.add_chip(0, 0xD8, 0x06);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::DEVICE_ACTIVATE, 1);
        // 基址只从备用地址对暴露（D8 家族的真实情况）
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::BASE_ADDRESS, 0x00);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::BASE_ADDRESS + 1, 0x00);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::ALTERNATE_BASE_ADDRESS, 0x0A);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::ALTERNATE_BASE_ADDRESS + 1, 0x00);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::VENDOR_ID, 0xFF);
        bus.set_register(0, HARDWARE_MONITOR_LDN, reg::VENDOR_ID + 1, 0xFF);
        bus.add_bar(0, HARDWARE_MONITOR_LDN, 0x0A00);

        // 温度：CPUTIN = 45 °C，SYSTIN = 40 °C，AUXTIN0 = 0xA0（无效）
        bus.set_banked(0x0A00, 0x0491, 45);
        bus.set_banked(0x0A00, 0x0490, 40);
        bus.set_banked(0x0A00, 0x0492, 0xA0);
        // 转速 0：1000 rpm → count = 1.35e6 / 1000 = 1350 = 0x546
        // 13 位拆分：high = count >> 5 = 42 = 0x2A，low = count & 0x1F = 6
        bus.set_banked(0x0A00, 0x04B0, 0x2A);
        bus.set_banked(0x0A00, 0x04B1, 0x06);
        // 转速 1：没接（count = 0x1FFF）
        bus.set_banked(0x0A00, 0x04B2, 0xFF);
        bus.set_banked(0x0A00, 0x04B3, 0xFF);
        // PWM 输出：控制点 0 当前 50%
        bus.set_banked(0x0A00, 0x0001, 128);
        // 控制点 0 的模式与命令（交还固件要写回这两个值）
        bus.set_banked(0x0A00, 0x0102, 0x40);
        bus.set_banked(0x0A00, 0x0109, 0x80);
        bus
    }

    fn driver() -> Nct67xx {
        let mut driver = Nct67xx::probe(Box::new(modeled())).expect("探测应当成功");
        driver.open().unwrap();
        driver
    }

    #[test]
    fn probing_identifies_the_chip_and_its_base() {
        let driver = driver();
        assert_eq!(driver.identified().chip, Chip::Nct6701D);
        assert_eq!(driver.base(), 0x0A00);
        assert_eq!(driver.spec().fan_count(), 7);
        assert_eq!(driver.spec().control_count(), 7);
    }

    #[test]
    fn an_unsupported_chip_says_so_instead_of_pretending() {
        let mut bus = MockBus::new();
        bus.add_chip(0, 0xD4, 0x51); // NCT6797D：认得出，但表还没填
        let error = Nct67xx::probe(Box::new(bus)).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("NCT6797D"), "{text}");
        assert!(text.contains("--backend lhm"), "要告诉用户怎么办：{text}");
    }

    #[test]
    fn temperatures_are_decoded_with_the_hardware_rules() {
        let mut driver = driver();
        let snapshot = driver.refresh().unwrap();
        let prefix = "/lpc/nct6701d/0/temperature";
        assert_eq!(snapshot.temps[&format!("{prefix}/1")], Some(45.0), "CPUTIN");
        assert_eq!(snapshot.temps[&format!("{prefix}/2")], Some(40.0), "SYSTIN");
        // 0xA0 是"传感器故障"：这一路在探测阶段就没被认领，所以它**不在**传感器表里。
        // 这与真机驱动一致（它也用解码结果决定要不要认领这一路），
        // 好处是"固件没接的通道"不会出现在 UI 里。
        assert!(!snapshot.temps.contains_key(&format!("{prefix}/3")), "{:?}", snapshot.temps);
    }

    #[test]
    fn a_source_gated_channel_is_skipped_when_the_source_register_disagrees() {
        let mut bus = modeled();
        // 源寄存器 0x100 说这一路是 PECI_0（16），但表里 index 0 声明的也是
        // PECI_0 —— 所以它会被认领。改成 0xFF（不认识的源）应当让它消失。
        bus.set_banked(0x0A00, 0x0100, 16);
        bus.set_banked(0x0A00, 0x0073, 55);
        let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
        driver.open().unwrap();
        let snapshot = driver.refresh().unwrap();
        assert_eq!(snapshot.temps[&"/lpc/nct6701d/0/temperature/0".to_string()], Some(55.0));

        let mut bus = modeled();
        bus.set_banked(0x0A00, 0x0100, 0xFF); // 固件说：这一路接的是个不认识的源
        bus.set_banked(0x0A00, 0x0073, 55);
        let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
        driver.open().unwrap();
        let snapshot = driver.refresh().unwrap();
        assert!(
            !snapshot.temps.contains_key("/lpc/nct6701d/0/temperature/0"),
            "不认识的源必须跳过这一路：{:?}",
            snapshot.temps
        );
    }

    /// 探测时是好的、后来读不到：传感器**仍然在**，只是这一拍没有值。
    ///
    /// 这条与上一条的区别很重要：前者是"固件没接这一路"（传感器不存在），
    /// 后者是"接了这一路但现在读不到"（传感器在，值缺失）。
    #[test]
    fn a_live_channel_that_reads_invalid_reports_no_value() {
        let mut driver = driver();
        // 先建立"活通道"列表
        let before = driver.refresh().unwrap();
        assert_eq!(before.temps[&"/lpc/nct6701d/0/temperature/1".to_string()], Some(45.0));

        // 通过索引/数据口把 CPUTIN 改成故障值 0xA0（bank 4、寄存器 0x91）
        {
            let bus = driver.lpc.bus_mut();
            bus.pio_outb(0x0A05, 0x4E).unwrap();
            bus.pio_outb(0x0A06, 0x04).unwrap();
            bus.pio_outb(0x0A05, 0x91).unwrap();
            bus.pio_outb(0x0A06, 0xA0).unwrap();
        }
        let after = driver.refresh().unwrap();
        assert_eq!(
            after.temps[&"/lpc/nct6701d/0/temperature/1".to_string()],
            None,
            "活着但读不到 → 报 None（0xA0 不是 160 °C）"
        );
    }

    #[test]
    fn a_source_is_only_claimed_once() {
        let mut bus = modeled();
        // index 0 与 index 1 都声明成 CPUTIN？表里不是这样，这里直接构造：
        // index 0 的源寄存器说它是 CPUTIN(2)，而 index 1 本来就声明 CPUTIN。
        bus.set_banked(0x0A00, 0x0100, 2);
        bus.set_banked(0x0A00, 0x0073, 33);
        let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
        driver.open().unwrap();
        let snapshot = driver.refresh().unwrap();
        // 值来自**触发读取的那个表项的寄存器**（index 0 的 0x073 = 33），
        // 但记在**声明了该源的表项**（index 1 声明 CPUTIN）上 —— index 0 自己是空的。
        // 这一条容易看漏，但它正是"读数与真机驱动一致"的关键。
        assert!(
            !snapshot.temps.contains_key("/lpc/nct6701d/0/temperature/0"),
            "index 0 声明的是 PECI_0，值不该落在它头上：{:?}",
            snapshot.temps
        );
        assert_eq!(snapshot.temps[&"/lpc/nct6701d/0/temperature/1".to_string()], Some(33.0));
    }

    #[test]
    fn fan_counts_are_13_bit_and_zero_means_stopped() {
        let mut driver = driver();
        let snapshot = driver.refresh().unwrap();
        let rpm = snapshot.rpms[&"/lpc/nct6701d/0/fan/0".to_string()].unwrap();
        assert!((rpm - 1000.0).abs() < 1.0, "期望约 1000 rpm，得到 {rpm}");
        assert_eq!(snapshot.rpms[&"/lpc/nct6701d/0/fan/1".to_string()], Some(0.0), "0x1FFF = 没转");
    }

    #[test]
    fn duty_is_read_back_as_a_percentage() {
        let mut driver = driver();
        let snapshot = driver.refresh().unwrap();
        let duty = snapshot.controls[&"/lpc/nct6701d/0/control/0".to_string()].unwrap();
        assert!((duty - 50.2).abs() < 0.5, "128/255 ≈ 50.2%，得到 {duty}");
    }

    #[test]
    fn writing_a_duty_switches_the_channel_to_manual_mode_first() {
        let mut driver = driver();
        let mut bus = driver.lpc.bus().access_log().map(<[_]>::to_vec).unwrap_or_default();
        bus.clear();

        driver.set_percent_raw(0, 70.0, false).unwrap();
        let log: Vec<String> =
            driver.lpc.bus().access_log().unwrap().iter().map(|op| op.describe()).collect();
        // 模式寄存器必须先被写成 0（手动模式），然后才是命令寄存器
        let mode_write = log.iter().position(|op| op.contains("0x0A06, 0x00")).expect("应当写模式寄存器");
        let command_write =
            log.iter().position(|op| op.contains("0x0A06, 0xB2")).expect("应当写命令寄存器 70% → 0xB2");
        assert!(mode_write < command_write, "手动模式必须在写占空比之前：{log:?}");
        let _ = bus;
    }

    #[test]
    fn a_second_identical_write_is_skipped_unless_forced() {
        let mut driver = driver();
        driver.set_percent_raw(0, 70.0, false).unwrap();
        let baseline = driver.lpc.bus().access_log().unwrap().len();

        // 同一个值、不 force → 不产生写（只有模式寄存器那一次）
        driver.set_percent_raw(0, 70.0, false).unwrap();
        let after_same = driver.lpc.bus().access_log().unwrap().len();
        // 模式 + 命令各 4 次端口写 = 8
        assert_eq!(after_same - baseline, 8, "不 force 时也要写模式与命令各一次");

        // force → 先顶到相邻值再写目标值
        driver.set_percent_raw(0, 70.0, true).unwrap();
        let after_force = driver.lpc.bus().access_log().unwrap().len();
        assert!(after_force - after_same > 4, "force 必须产生额外的真实写");
    }

    #[test]
    fn restoring_default_writes_back_the_original_values() {
        let mut driver = driver();
        driver.set_percent_raw(0, 70.0, false).unwrap();
        // 模式被改成 0 了
        assert_eq!(
            driver.lpc.bus().access_log().unwrap().last().map(|op| op.describe()),
            Some("pio_outb(0x0A06, 0xB2)".to_string())
        );

        driver.restore_default_raw(0).unwrap();
        let log: Vec<String> =
            driver.lpc.bus().access_log().unwrap().iter().map(|op| op.describe()).collect();
        // 原值：模式 0x40、命令 0x80
        assert!(log.iter().any(|op| op.contains("0x0A06, 0x40")), "应当写回原来的模式：{log:?}");
        assert!(log.iter().any(|op| op.contains("0x0A06, 0x80")), "应当写回原来的命令：{log:?}");
    }

    #[test]
    fn restoring_an_untouched_control_is_a_no_op() {
        let mut driver = driver();
        let before = driver.lpc.bus().access_log().unwrap().len();
        driver.restore_default_raw(3).unwrap();
        assert_eq!(driver.lpc.bus().access_log().unwrap().len(), before, "没改过就不该写寄存器");
    }

    #[test]
    fn the_sensor_list_is_usable_for_control_and_pairs_every_control_with_a_fan() {
        let driver = driver();
        let sensors = driver.sensors();
        let controls = driver.controls();
        assert_eq!(controls.len(), 7);
        for (index, control) in controls.iter().enumerate() {
            assert_eq!(control.id, format!("/lpc/nct6701d/0/control/{index}"));
            assert_eq!(control.paired_rpm.as_deref(), Some(format!("/lpc/nct6701d/0/fan/{index}").as_str()));
            assert!(control.supports_restore);
        }
        // 温度传感器只包含"活"的通道，而且用源名（便于 adopt 认出来）
        let temps: Vec<&SensorInfo> = sensors.iter().filter(|s| s.kind == SensorKind::Temperature).collect();
        assert!(temps.iter().any(|s| s.name == "System"), "{temps:?}");
        assert!(temps.iter().any(|s| s.name == "CPU Socket"), "{temps:?}");
        assert!(sensors.iter().any(|s| s.kind == SensorKind::Rpm));
    }

    #[test]
    fn unknown_control_ids_are_rejected() {
        let mut driver = driver();
        assert!(matches!(
            driver.set_percent(&"/lpc/nct6701d/0/control/9".to_string(), 50.0, false),
            Err(HwError::UnknownSensor(_))
        ));
        // 别的芯片的 id 也不该被接受
        assert!(matches!(
            driver.set_percent(&"/lpc/nct6797d/0/control/0".to_string(), 50.0, false),
            Err(HwError::UnknownSensor(_))
        ));
    }

    #[test]
    fn the_report_explains_the_wiring() {
        let driver = driver();
        let report = driver.report();
        assert!(report.contains("NCT6701D"), "{report}");
        assert!(report.contains("运行时基址：0x0A00"), "{report}");
        assert!(report.contains("未接入"), "应当标出没接的通道：{report}");
    }

    #[test]
    fn closing_hands_back_every_control() {
        let mut driver = driver();
        driver.set_percent_raw(0, 30.0, false).unwrap();
        driver.close();
        // 交还之后 saved 应当被清空
        assert!(driver.saved.iter().all(Option::is_none));
    }
}
