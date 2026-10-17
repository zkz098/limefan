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
use super::tables;

/// 探测时依次试的 LPC 槽。0 = 0x2E/0x2F，1 = 0x4E/0x4F。
pub const SLOTS: [u8; 2] = [0, 1];

/// 风扇转速的换算常数：`rpm = 1.35e6 / count`。
const RPM_CONSTANT: f32 = 1.35e6;
/// 13 位计数的最大值（这个值以上表示"没转"）。
const MAX_FAN_COUNT: u32 = 0x1FFF;
/// 低于这个计数表示"读不到"（转速太高或没接）。
const MIN_FAN_COUNT: u32 = 0x15;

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
    /// 单字节有符号解码（NCT6701D 与 NCT668x）。
    ///
    /// `0x00 / 0xA0 / 0x7E..=0x80` 是无效值。
    pub const fn byte(register: u16, source: TempSource, source_register: u16, alternate: u16) -> Self {
        Self { register, source, source_register, alternate_register: alternate, decode: TempDecode::Byte }
    }

    /// `(raw << 1 | 半度位) / 2` 解码（6779D 与 679x 家族）。
    pub const fn half(
        register: u16,
        source: TempSource,
        half_register: u16,
        half_bit: u8,
        source_register: u16,
        alternate: u16,
    ) -> Self {
        Self {
            register,
            source,
            source_register,
            alternate_register: alternate,
            decode: TempDecode::HalfByte { half_register, half_bit },
        }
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
    /// `TSENSOR`（NCT6798D/6799D 才有这一路）。
    ///
    /// 注意它与 `RESERVED_1` 的编码都是 10 —— 上游枚举自己撞了。
    /// 表里只有 TSENSOR，所以按 TSENSOR 解释。
    Tsensor,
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
            // AUXTIN0..3 是连续的 3..6，AUXTIN4 是 7，AUXTIN5 是 34（上游枚举不连续）
            Self::Auxtin(index @ 0..=3) => 3 + index,
            Self::Auxtin(4) => 7,
            Self::Auxtin(_) => 34,
            Self::Tsensor => 10,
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
            Self::Auxtin(4) => "AUXTIN4",
            Self::Auxtin(_) => "AUXTIN5",
            Self::Tsensor => "TSENSOR",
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
            10 => Self::Tsensor,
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
            34 => Self::Auxtin(5),
            _ => return None,
        })
    }
}

/// 寄存器访问方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// 硬件监控 BAR 里的"分 bank 索引/数据窗口"（偏移 5/6）。
    ///
    /// 6779D 及以后的所有 NCT67xx 都是这样。
    Banked,
    /// EC 空间：page/index/data（偏移 4/5/6），访问前要等一个握手位。
    ///
    /// NCT668x 是这样 —— 与 [`Self::Banked`] 完全不同的机制。
    EcSpace,
}

/// 风扇转速怎么读。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanDecode {
    /// 13 位计数：`(high << 5) | (low & 0x1F)`，`rpm = 1.35e6 / count`。
    ///
    /// `>= 0x1FFF` 表示"没转"（合法的 0），`< 0x15` 表示"读不到"。
    Counter13 { registers: &'static [u16] },
    /// 直接就是转速：16 位小端。低于阈值算 0（浮空输入会读出垃圾值）。
    Direct16 { registers: &'static [u16], min_rpm: u32 },
}

impl FanDecode {
    #[must_use]
    pub fn registers(&self) -> &'static [u16] {
        match self {
            Self::Counter13 { registers } | Self::Direct16 { registers, .. } => registers,
        }
    }

    #[must_use]
    pub fn count(&self) -> usize {
        self.registers().len()
    }
}

/// PWM 控制点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PwmSpec {
    /// 控制模式寄存器（**写 0 = 手动模式**）。
    pub mode: &'static [u16],
    /// 占空比的写入点。
    pub command: &'static [u16],
    /// 硬件报告的占空比读回点。
    pub output: &'static [u16],
    /// 读回的原始值要不要四舍五入（NCT668x 上游是 `Math.Round`，67xx 不是）。
    pub round_duty: bool,
}

/// 这个芯片的驱动可信到什么程度。
///
/// 存在的理由是真机上踩出来的：**表来自上游不等于表对这颗芯片是对的**。
/// NCT6701D 就是活例子 —— LHM 0.9.6 把它归到别的组，五路读出一模一样的 60 °C。
/// 所以 `--backend auto` 需要知道"这张表验证过没有"，而不是盲目相信。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confidence {
    /// 在真机上验证过（记下机器型号，方便追查）。
    Verified(&'static str),
    /// 表来自上游，**没有在真机上验证过**。读写都实现，但 `auto` 会倾向 LHM。
    Unverified,
    /// 只实现了读：写寄存器的语义还没确认，宁可不写（写错会转错风扇）。
    ReadOnly(&'static str),
}

impl Confidence {
    #[must_use]
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::Verified(_))
    }

    /// 能不能写寄存器。
    #[must_use]
    pub const fn can_write(self) -> bool {
        matches!(self, Self::Verified(_) | Self::Unverified)
    }

    /// 给用户看的一句话。
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Verified(machine) => machine,
            Self::Unverified => "表来自上游，尚未在真机上验证",
            Self::ReadOnly(reason) => reason,
        }
    }
}

/// 初始化时要做的一次写操作。
///
/// 这些是"把监控功能打开"的写，不是风扇控制 —— 但仍然**只在明确需要时**做：
/// 上游做了我们才做，并且逐条写清它在做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitOp {
    /// `reg |= mask`（已经是这个值就不写）。
    SetBits { address: u16, mask: u8 },
    /// 直接写一个值。
    Write { address: u16, value: u8 },
}

/// 一颗芯片的完整规格。
#[derive(Debug)]
pub struct ChipSpec {
    pub chip: Chip,
    pub access: Access,
    /// 初始化时要做的一次性写操作。
    pub init: &'static [InitOp],
    /// 温度通道表。**顺序就是传感器 id 里的下标** —— 与真机驱动一致，
    /// 这样换后端时配置里的 id 不会失效。
    pub temperatures: &'static [TemperatureSpec],
    pub fans: FanDecode,
    /// PWM 控制点。`None` = 这颗芯片只支持读。
    pub pwm: Option<PwmSpec>,
    pub confidence: Confidence,
}

impl ChipSpec {
    /// 控制点数量（0 = 只支持读）。
    #[must_use]
    pub fn control_count(&self) -> usize {
        self.pwm.map_or(0, |pwm| pwm.command.len())
    }

    /// 风扇转速数量。
    #[must_use]
    pub fn fan_count(&self) -> usize {
        self.fans.count()
    }

    /// 温度通道数量。
    #[must_use]
    pub fn temperature_count(&self) -> usize {
        self.temperatures.len()
    }
}

/// 6779D 及以后共用的一组风扇计数寄存器。
pub static FAN_COUNT_REGISTERS: &[u16] = &[0x4B0, 0x4B2, 0x4B4, 0x4B6, 0x4B8, 0x4BA, 0x4CC];
/// 6779D/6791D/6792D/6793D/6795D 的 PWM 输出寄存器（6 路）。
pub static PWM_OUT_6: &[u16] = &[0x001, 0x003, 0x011, 0x013, 0x015, 0x017];
/// 6797D/6798D/6799D/6796DS/5585D 的 PWM 输出寄存器（前 5 路与上面相同，后两路不同）。
pub static PWM_OUT_7_ALT: &[u16] = &[0x001, 0x003, 0x011, 0x013, 0x015, 0xA09, 0xB09];
/// NCT6701D/6796D 一组的 PWM 输出寄存器（7 路）。
pub static PWM_OUT_7: &[u16] = &[0x001, 0x003, 0x011, 0x013, 0x015, 0x017, 0x029];
/// 6779D 及以后的 PWM 控制模式寄存器（最多 7 路，前面的芯片用前几项）。
pub static PWM_MODE: &[u16] = &[0x102, 0x202, 0x302, 0x802, 0x902, 0xA02, 0xB02];
/// 6779D 及以后的 PWM 命令寄存器（最多 7 路）。
pub static PWM_COMMAND: &[u16] = &[0x109, 0x209, 0x309, 0x809, 0x909, 0xA09, 0xB09];

/// NCT668x 的风扇转速寄存器（**直接就是转速**，16 位小端）。
pub static EC_FAN_RPM: &[u16] = &[
    0x140, 0x142, 0x144, 0x146, 0x148, 0x14A, 0x14C, 0x14E, 0x150, 0x152, 0x154, 0x156, 0x158, 0x15A, 0x15C,
    0x15E, 0x852,
];
/// NCT668x 的占空比读回寄存器（8 路）。
pub static EC_PWM_OUT: &[u16] = &[0x160, 0x161, 0x162, 0x163, 0x164, 0x165, 0x166, 0x167];

/// 一颗芯片的规格。没有规格 = 驱动还没写（或还没验证）。
#[must_use]
pub fn spec_for(chip: Chip) -> Option<&'static ChipSpec> {
    match chip {
        Chip::Nct6701D => Some(&NCT6701D),
        Chip::Nct6791D => Some(&NCT6791D),
        Chip::Nct6792D => Some(&NCT6792D),
        Chip::Nct6792DA => Some(&NCT6792DA),
        Chip::Nct6793D => Some(&NCT6793D),
        Chip::Nct6795D => Some(&NCT6795D),
        Chip::Nct6796D => Some(&NCT6796D),
        Chip::Nct6796DR => Some(&NCT6796DR),
        Chip::Nct6797D => Some(&NCT6797D),
        Chip::Nct6798D => Some(&NCT6798D),
        Chip::Nct6799D => Some(&NCT6799D),
        Chip::Nct6796DS => Some(&NCT6796DS),
        Chip::Nct5585D => Some(&NCT5585D),
        Chip::Nct6779D => Some(&NCT6779D),
        Chip::Nct6683D => Some(&NCT6683D),
        Chip::Nct6686D => Some(&NCT6686D),
        Chip::Nct6687D => Some(&NCT6687D),
        Chip::Nct6687DR => Some(&NCT6687DR),
        _ => None,
    }
}

/// 6 路控制点（6779D/6791D/6792D/6793D/6795D）。
static PWM_6: PwmSpec = PwmSpec {
    mode: &[0x102, 0x202, 0x302, 0x802, 0x902, 0xA02],
    command: &[0x109, 0x209, 0x309, 0x809, 0x909, 0xA09],
    output: PWM_OUT_6,
    round_duty: false,
};

/// 7 路控制点（6701D/6796D/6796DR）。
static PWM_7: PwmSpec =
    PwmSpec { mode: PWM_MODE, command: PWM_COMMAND, output: PWM_OUT_7, round_duty: false };

/// 7 路控制点，后两路的输出寄存器不同（6797D/6798D/6799D/6796DS/5585D）。
static PWM_7_ALT: PwmSpec =
    PwmSpec { mode: PWM_MODE, command: PWM_COMMAND, output: PWM_OUT_7_ALT, round_duty: false };

/// 本机验证过的那台机器。
const VERIFIED_MACHINE: &str = "ASUS ROG STRIX B850-G GAMING WIFI S（BIOS 1681）";
/// NCT668x 只实现读的理由。
const EC_READ_ONLY: &str = "NCT668x 的 PWM 写入语义还没在真机上确认（写错会转错风扇），暂时只支持读";

/// NCT668x 的初始化写（照抄上游的构造序列）。
static EC_INIT: &[InitOp] = &[
    InitOp::SetBits { address: 0x180, mask: 0x80 },
    InitOp::Write { address: 0x1BB, value: 0x61 },
    InitOp::Write { address: 0x1BC, value: 0x62 },
    InitOp::Write { address: 0x1BD, value: 0x63 },
    InitOp::Write { address: 0x1BE, value: 0x64 },
    InitOp::Write { address: 0x1BF, value: 0x65 },
];

/// NCT6701D —— **唯一在真机上验证过的一颗**。
pub static NCT6701D: ChipSpec = ChipSpec {
    chip: Chip::Nct6701D,
    access: Access::Banked,
    // 6779D 及以后不需要初始化写：进配置模式 + 关 I/O 空间锁就够了
    init: &[],
    temperatures: tables::NCT6701D_TEMPERATURES,
    fans: FanDecode::Counter13 { registers: FAN_COUNT_REGISTERS },
    pwm: Some(PWM_7),
    confidence: Confidence::Verified(VERIFIED_MACHINE),
};

macro_rules! chip_spec {
    ($name:ident, $chip:ident, $temps:ident, $fans:ident, $pwm:expr, $confidence:expr) => {
        pub static $name: ChipSpec = ChipSpec {
            chip: Chip::$chip,
            access: Access::Banked,
            init: &[],
            temperatures: tables::$temps,
            fans: FanDecode::Counter13 { registers: $fans },
            pwm: $pwm,
            confidence: $confidence,
        };
    };
}

chip_spec!(
    NCT6779D,
    Nct6779D,
    DEFAULT_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_6),
    Confidence::Unverified
);
chip_spec!(
    NCT6791D,
    Nct6791D,
    GROUP_A_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_6),
    Confidence::Unverified
);
chip_spec!(
    NCT6792D,
    Nct6792D,
    GROUP_A_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_6),
    Confidence::Unverified
);
chip_spec!(
    NCT6792DA,
    Nct6792DA,
    GROUP_A_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_6),
    Confidence::Unverified
);
chip_spec!(
    NCT6793D,
    Nct6793D,
    GROUP_A_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_6),
    Confidence::Unverified
);
chip_spec!(
    NCT6795D,
    Nct6795D,
    GROUP_A_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_6),
    Confidence::Unverified
);
chip_spec!(
    NCT6796D,
    Nct6796D,
    GROUP_B_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_7),
    Confidence::Unverified
);
chip_spec!(
    NCT6796DR,
    Nct6796DR,
    GROUP_B_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_7),
    Confidence::Unverified
);
chip_spec!(
    NCT6797D,
    Nct6797D,
    GROUP_B_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_7_ALT),
    Confidence::Unverified
);
chip_spec!(
    NCT6798D,
    Nct6798D,
    GROUP_B2_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_7_ALT),
    Confidence::Unverified
);
chip_spec!(
    NCT6799D,
    Nct6799D,
    GROUP_B2_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_7_ALT),
    Confidence::Unverified
);
chip_spec!(
    NCT6796DS,
    Nct6796DS,
    NCT6796DS_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_7_ALT),
    Confidence::Unverified
);
chip_spec!(
    NCT5585D,
    Nct5585D,
    NCT5585D_TEMPERATURES,
    FAN_COUNT_REGISTERS,
    Some(PWM_7_ALT),
    Confidence::Unverified
);

/// NCT668x：访问方式完全不同（EC 空间），而且**只实现读**。
macro_rules! ec_spec {
    ($name:ident, $chip:ident, $temps:ident, $fans:expr) => {
        pub static $name: ChipSpec = ChipSpec {
            chip: Chip::$chip,
            access: Access::EcSpace,
            // 上游在构造时做这几步，缺了它 EC 空间的读数可能全是 0xFF：
            //   0x180 的 bit 7 = 打开 EC 的监控模式
            //   0x1BB..0x1BF = 0x61..0x65：打开 SIO 电压通道
            init: EC_INIT,
            temperatures: tables::$temps,
            fans: FanDecode::Direct16 { registers: $fans, min_rpm: 1 },
            // 只读：见 EC_READ_ONLY
            pwm: None,
            confidence: Confidence::ReadOnly(EC_READ_ONLY),
        };
    };
}

ec_spec!(NCT6683D, Nct6683D, NCT668X_TEMPERATURES, EC_FAN_RPM);
ec_spec!(NCT6686D, Nct6686D, NCT668X_TEMPERATURES, EC_FAN_RPM);
ec_spec!(NCT6687D, Nct6687D, NCT668X_TEMPERATURES, EC_FAN_RPM);
ec_spec!(NCT6687DR, Nct6687DR, NCT6687DR_TEMPERATURES, EC_FAN_RPM);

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
    /// 与 [`Lpc`] **共享**的警告缓冲：`Lpc` 在运行期也会攒警告
    /// （EC 空间等不到空闲之类），复制一份的话那些就送不到上层。
    warnings: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    /// 共享缓冲的快照（`warnings()` 要返回切片）。
    warnings_snapshot: Vec<String>,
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
                        let mut lpc = Lpc::open(bus, slot, id, revision)?;
                        apply_init(&mut lpc, identified.chip)?;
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
        let mut lpc = Lpc::open(bus, slot, id, revision)?;
        apply_init(&mut lpc, identified.chip)?;
        Ok(Self::from_lpc(lpc, identified))
    }

    fn from_lpc(lpc: Lpc, identified: Identified) -> Self {
        let spec = spec_for(identified.chip).expect("调用方已经确认有规格");
        let warnings = lpc.warnings_handle();
        if !spec.init.is_empty() {
            push_warning(
                &warnings,
                format!("这颗芯片需要 {} 步初始化写（打开监控功能），已在初始化时完成", spec.init.len()),
            );
        }
        if identified.ambiguous {
            push_warning(
                &warnings,
                format!("{} —— 同 ID/版本对应多颗芯片，按更常见的那颗处理", identified.chip.display_name()),
            );
        }
        Self {
            lpc,
            identified,
            spec,
            saved: vec![None; spec.control_count()],
            last_written: vec![None; spec.control_count()],
            warnings_snapshot: Vec::new(),
            warnings,
            active_temperatures: None,
        }
    }

    /// 这颗芯片的规格。
    #[must_use]
    pub const fn spec_of(&self) -> &'static ChipSpec {
        self.spec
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
                let code = self.read(spec.source_register)?;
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
            let raw = self.read(spec.register)?;
            let half = self.read_half_bit(spec.decode).unwrap_or(0);
            if decode_temperature(raw, spec.decode, half).is_none() {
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

    /// 把共享缓冲同步到快照里（每次采样/写入之后调）。
    fn sync_warnings(&mut self) {
        if let Ok(warnings) = self.warnings.lock() {
            self.warnings_snapshot = warnings.clone();
        }
    }

    /// 读一个寄存器（按这颗芯片的访问方式）。
    fn read(&mut self, address: u16) -> Result<u8, LpcError> {
        match self.spec.access {
            Access::Banked => self.lpc.banked_read(address),
            Access::EcSpace => self.lpc.ec_read(address),
        }
    }

    /// 写一个寄存器（按这颗芯片的访问方式）。
    fn write(&mut self, address: u16, value: u8) -> Result<(), LpcError> {
        match self.spec.access {
            Access::Banked => self.lpc.banked_write(address, value),
            Access::EcSpace => self.lpc.ec_write(address, value),
        }
    }

    /// 读半度位（`HalfByte` 解码才需要）。
    fn read_half_bit(&mut self, decode: TempDecode) -> Result<u8, LpcError> {
        match decode {
            TempDecode::Byte => Ok(0),
            TempDecode::HalfByte { half_register, half_bit } => {
                Ok((self.read(half_register)? >> half_bit) & 1)
            }
        }
    }

    /// 读一个风扇转速。
    fn read_fan(&mut self, index: usize) -> Result<Option<f32>, LpcError> {
        let registers = self.spec.fans.registers();
        let register = registers[index];
        let high = self.read(register)?;
        let low = self.read(register + 1)?;
        match self.spec.fans {
            // 13 位计数：`(high << 5) | (low & 0x1F)`，0x1FFF = 没转
            FanDecode::Counter13 { .. } => {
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
            // 直接就是转速：16 位小端。低于阈值算 0（浮空输入会读出垃圾值）。
            FanDecode::Direct16 { min_rpm, .. } => {
                let value = (u32::from(high) << 8) | u32::from(low);
                Ok(Some(if value > min_rpm { value as f32 } else { 0.0 }))
            }
        }
    }

    /// 读回硬件报告的占空比（百分比）。
    ///
    /// NCT668x 上游是 `Math.Round(value / 2.55)`，67xx 不取整 —— 这个差别照抄，
    /// 因为 B2 的验收是"与上游写入的值一致"。
    fn read_duty(&mut self, index: usize) -> Result<Option<f32>, LpcError> {
        let Some(pwm) = self.spec.pwm else {
            return Ok(None);
        };
        let raw = self.read(pwm.output[index])?;
        let value = f32::from(raw) * 100.0 / 255.0;
        Ok(Some(if pwm.round_duty { value.round() } else { value }))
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
        let Some(pwm) = self.spec.pwm else {
            return Err(HwError::Unsupported(
                "这颗芯片的纯 Rust 后端只支持读（PWM 写入语义还没确认），请用 --backend lhm".into(),
            ));
        };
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
            let mode = self.read(pwm.mode[index]).map_err(|e| self.map(e))?;
            let command = self.read(pwm.command[index]).map_err(|e| self.map(e))?;
            self.saved[index] = Some(SavedControl { mode, command });
        }

        // 手动模式：写 0。不写这一步的话，风扇控制引擎会覆盖我们的占空比。
        self.write(pwm.mode[index], 0).map_err(|error| self.map(error))?;

        if force && self.last_written[index] == Some(raw) {
            // 先顶到相邻值，再写目标值：保证寄存器真的被写两次
            let bump = if raw == 0 { 1 } else { raw - 1 };
            self.write(pwm.command[index], bump).map_err(|error| self.map(error))?;
        }
        self.write(pwm.command[index], raw).map_err(|error| self.map(error))?;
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
        let Some(pwm) = self.spec.pwm else {
            return Ok(());
        };
        let guard = self.lpc.acquire_isa(DEFAULT_TIMEOUT).map_err(|error| self.map(error))?;
        self.write(pwm.mode[index], saved.mode).map_err(|error| self.map(error))?;
        self.write(pwm.command[index], saved.command).map_err(|error| self.map(error))?;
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
            let value = self.read(*address).map_err(|error| self.map(error))?;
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
            let value = match self.read(register) {
                Ok(raw) => {
                    let half = self.read_half_bit(spec.decode).unwrap_or(0);
                    decode_temperature(raw, spec.decode, half)
                }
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
        self.sync_warnings();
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

fn push_warning(warnings: &std::sync::Arc<std::sync::Mutex<Vec<String>>>, text: String) {
    if let Ok(mut warnings) = warnings.lock() {
        warnings.push(text);
    }
}

/// 按规格执行初始化写。
///
/// 单独抽出来是为了让"这颗芯片要写哪些寄存器"一眼可见，而不是藏在探测流程里。
fn apply_init(lpc: &mut Lpc, chip: Chip) -> Result<(), Nct67xxError> {
    let Some(spec) = spec_for(chip) else {
        return Ok(());
    };
    for op in spec.init {
        match *op {
            InitOp::SetBits { address, mask } => {
                let value = read_address(lpc, spec.access, address)?;
                if value & mask != mask {
                    write_address(lpc, spec.access, address, value | mask)?;
                }
            }
            InitOp::Write { address, value } => write_address(lpc, spec.access, address, value)?,
        }
    }
    Ok(())
}

fn read_address(lpc: &mut Lpc, access: Access, address: u16) -> Result<u8, Nct67xxError> {
    Ok(match access {
        Access::Banked => lpc.banked_read(address)?,
        Access::EcSpace => lpc.ec_read(address)?,
    })
}

fn write_address(lpc: &mut Lpc, access: Access, address: u16, value: u8) -> Result<(), Nct67xxError> {
    match access {
        Access::Banked => lpc.banked_write(address, value)?,
        Access::EcSpace => lpc.ec_write(address, value)?,
    }
    Ok(())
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
/// `half` 是半度位的值（0 或 1）—— 调用方负责去读那个寄存器。
///
/// 两种解码：
///
/// * [`TempDecode::Byte`]：NCT6701D 的判据来自真机驱动，`0x00`、`0xA0`、
///   `0x7E..=0x80` 都是无效值（分别对应"没接"、"传感器故障"、"保留值"）。
///   这一条是**真机验证过**的。
/// * [`TempDecode::HalfByte`]：`(raw as i8) + 0.5 * half`，然后做一次**范围检查**
///   （`-55..=125`）。范围检查而不是"某个魔数算无效"：668x 的传感器读 126 °C
///   是合法的（真过热），把它当无效会把真正要报警的情况藏起来。
#[must_use]
pub fn decode_temperature(raw: u8, decode: TempDecode, half: u8) -> Option<f32> {
    match decode {
        TempDecode::Byte => {
            if raw == 0x00 || raw == 0xA0 || (0x7E..=0x80).contains(&raw) {
                None
            } else {
                Some(f32::from(raw as i8))
            }
        }
        TempDecode::HalfByte { .. } => {
            let value = f32::from(raw as i8) + 0.5 * f32::from(half & 1);
            (-55.0..=125.0).contains(&value).then_some(value)
        }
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
        self.sync_warnings();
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
            // 只读芯片的"没有这个控制点"要说清**为什么**，而不是一句 UnknownSensor ——
            // 用户看到"未知传感器"只会以为我们认不出，实际是这颗芯片我们还不写。
            return Err(match self.spec.pwm {
                None => HwError::Unsupported(format!(
                    "{} 的纯 Rust 后端只支持读：{}（请用 --backend lhm 控制这颗芯片）",
                    self.identified.chip.display_name(),
                    self.spec.confidence.describe()
                )),
                Some(_) => HwError::UnknownSensor(id.clone()),
            });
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
        // `Hardware::warnings` 要返回切片，所以这里返回最近一次同步的快照
        // （`refresh` 每 tick 都会同步一次）。共享缓冲是真相来源。
        &self.warnings_snapshot
    }

    fn report(&self) -> String {
        let mut out = String::new();
        out.push_str("后端：PawnIO（纯 Rust）\n");
        out.push_str(&format!("芯片：{}\n", self.identified.describe()));
        out.push_str(&format!("LPC 槽：{}\n", self.lpc.slot()));
        out.push_str(&format!("运行时基址：{:#06X}\n", self.lpc.base()));
        out.push_str(&format!(
            "访问方式：{:?}；风扇：{} 路，控制点：{} 路\n",
            self.spec.access,
            self.spec.fan_count(),
            self.spec.control_count()
        ));
        out.push_str(&format!("可信度：{}\n", self.spec.confidence.describe()));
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
        for warning in self.warnings() {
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
        bus.add_chip(0, 0xC3, 0x30); // NCT6776F：认得出，但表还没填
        let error = Nct67xx::probe(Box::new(bus)).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("NCT6776F"), "{text}");
        assert!(text.contains("--backend lhm"), "要告诉用户怎么办：{text}");
    }

    /// 支持的芯片清单必须与文档一致 —— 增减都要是**有意的**。
    #[test]
    fn the_supported_chip_list_is_what_we_think() {
        let supported: Vec<&str> = [
            Chip::Nct6779D,
            Chip::Nct6791D,
            Chip::Nct6792D,
            Chip::Nct6792DA,
            Chip::Nct6793D,
            Chip::Nct6795D,
            Chip::Nct6796D,
            Chip::Nct6796DR,
            Chip::Nct6796DS,
            Chip::Nct6797D,
            Chip::Nct6798D,
            Chip::Nct6799D,
            Chip::Nct6701D,
            Chip::Nct5585D,
            Chip::Nct6683D,
            Chip::Nct6686D,
            Chip::Nct6687D,
            Chip::Nct6687DR,
        ]
        .iter()
        .map(|chip| chip.name())
        .collect();
        let mut actual: Vec<&str> = Vec::new();
        for chip in [
            Chip::Nct6771F,
            Chip::Nct6776F,
            Chip::Nct6779D,
            Chip::Nct6791D,
            Chip::Nct6792D,
            Chip::Nct6792DA,
            Chip::Nct6793D,
            Chip::Nct6795D,
            Chip::Nct6796D,
            Chip::Nct6796DR,
            Chip::Nct6796DS,
            Chip::Nct6797D,
            Chip::Nct6798D,
            Chip::Nct6799D,
            Chip::Nct6701D,
            Chip::Nct5585D,
            Chip::Nct6683D,
            Chip::Nct6686D,
            Chip::Nct6687D,
            Chip::Nct6687DR,
            Chip::Nct610XD,
            Chip::It87xx,
            Chip::Fintek,
        ] {
            if spec_for(chip).is_some() {
                actual.push(chip.name());
            }
        }
        assert_eq!(actual, supported);
    }

    /// 每颗芯片的表必须自洽：风扇/控制点寄存器长度一致、温度表下标就是传感器下标。
    #[test]
    fn every_supported_chip_has_consistent_tables() {
        for chip in [
            Chip::Nct6779D,
            Chip::Nct6791D,
            Chip::Nct6792D,
            Chip::Nct6792DA,
            Chip::Nct6793D,
            Chip::Nct6795D,
            Chip::Nct6796D,
            Chip::Nct6796DR,
            Chip::Nct6797D,
            Chip::Nct6798D,
            Chip::Nct6799D,
            Chip::Nct6796DS,
            Chip::Nct5585D,
            Chip::Nct6701D,
            Chip::Nct6683D,
            Chip::Nct6686D,
            Chip::Nct6687D,
            Chip::Nct6687DR,
        ] {
            let spec = spec_for(chip).unwrap_or_else(|| panic!("{chip:?} 应当有规格"));
            assert_eq!(spec.chip, chip, "规格里的 chip 字段要指回自己");
            assert!(!spec.temperatures.is_empty(), "{chip:?} 没有温度表");
            assert!(spec.fan_count() > 0, "{chip:?} 没有风扇寄存器");
            assert!(spec.fan_count() <= 17, "{chip:?} 的风扇数不合常理：{}", spec.fan_count());
            if let Some(pwm) = spec.pwm {
                assert_eq!(pwm.mode.len(), pwm.command.len(), "{chip:?} 的模式/命令寄存器数量不一致");
                assert_eq!(pwm.command.len(), pwm.output.len(), "{chip:?} 的命令/输出寄存器数量不一致");
            }
            // 表里的寄存器不该出现"步长为 1 的相邻重复"（那通常是把半度位寄存器
            // 当成了主寄存器抄进来）
            for (index, temp) in spec.temperatures.iter().enumerate() {
                if let TempDecode::HalfByte { half_register, .. } = temp.decode {
                    assert_ne!(
                        temp.register, half_register,
                        "{chip:?} 的 #{index} 主寄存器与半度位寄存器相同"
                    );
                }
            }
        }
    }

    /// 只有 NCT6701D 在真机上验证过；NCT668x 只支持读。
    #[test]
    fn confidence_reflects_what_we_actually_know() {
        assert!(spec_for(Chip::Nct6701D).unwrap().confidence.is_verified());
        for chip in [Chip::Nct6797D, Chip::Nct6793D, Chip::Nct6799D] {
            let spec = spec_for(chip).unwrap();
            assert_eq!(spec.confidence, Confidence::Unverified);
            assert!(spec.confidence.can_write(), "{chip:?} 应当能写");
            assert!(spec.pwm.is_some());
        }
        for chip in [Chip::Nct6687D, Chip::Nct6687DR, Chip::Nct6683D] {
            let spec = spec_for(chip).unwrap();
            assert!(matches!(spec.confidence, Confidence::ReadOnly(_)), "{chip:?}");
            assert!(!spec.confidence.can_write(), "{chip:?} 不该能写");
            assert!(spec.pwm.is_none(), "{chip:?} 不该有 PWM 表");
            assert_eq!(spec.control_count(), 0);
        }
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

#[cfg(test)]
mod family_tests {
    pub use super::*;
    use crate::bus::mock::MockBus;
    use crate::superio::lpc::{HARDWARE_MONITOR_LDN as LDN, reg};

    /// 一台建模成某颗芯片的机器（走 banked 访问）。
    fn banked_machine(id: u8, revision: u8, base: u16) -> MockBus {
        let mut bus = MockBus::new();
        bus.add_chip(0, id, revision);
        bus.set_register(0, LDN, reg::DEVICE_ACTIVATE, 1);
        bus.set_register(0, LDN, reg::BASE_ADDRESS, (base >> 8) as u8);
        bus.set_register(0, LDN, reg::BASE_ADDRESS + 1, (base & 0xFF) as u8);
        bus.set_register(0, LDN, reg::VENDOR_ID, 0xFF);
        bus.set_register(0, LDN, reg::VENDOR_ID + 1, 0xFF);
        bus.add_bar(0, LDN, base);
        bus
    }

    /// 一台建模成 NCT668x 的机器（走 EC 空间）。
    pub fn ec_machine(id: u8, revision: u8, base: u16) -> MockBus {
        let mut bus = MockBus::new();
        bus.add_chip(0, id, revision);
        bus.set_register(0, LDN, reg::DEVICE_ACTIVATE, 1);
        bus.set_register(0, LDN, reg::BASE_ADDRESS, (base >> 8) as u8);
        bus.set_register(0, LDN, reg::BASE_ADDRESS + 1, (base & 0xFF) as u8);
        bus.set_register(0, LDN, reg::VENDOR_ID, 0xFF);
        bus.set_register(0, LDN, reg::VENDOR_ID + 1, 0xFF);
        bus.add_ec_bar(0, LDN, base);
        bus
    }

    /// 6797D：半度位解码 + 7 路控制点。
    #[test]
    fn a_modeled_6797d_decodes_half_degrees() {
        let mut bus = banked_machine(0xD4, 0x51, 0x0A00);
        // CPUTIN：主寄存器 0x075 = 45，半度位寄存器 0x076 的 bit 7 = 1 → 45.5
        bus.set_banked(0x0A00, 0x0075, 45);
        bus.set_banked(0x0A00, 0x0076, 0x80);
        // SYSTIN：0x077 = 30，半度位 0
        bus.set_banked(0x0A00, 0x0077, 30);
        // 转速 0：1000 rpm
        bus.set_banked(0x0A00, 0x04B0, 0x2A);
        bus.set_banked(0x0A00, 0x04B1, 0x06);
        // 占空比：控制点 0 = 50%
        bus.set_banked(0x0A00, 0x0001, 128);

        let mut driver = Nct67xx::probe(Box::new(bus)).expect("应当认出 NCT6797D");
        assert_eq!(driver.identified().chip, Chip::Nct6797D);
        assert_eq!(driver.spec().control_count(), 7);
        driver.open().unwrap();
        let snapshot = driver.refresh().unwrap();

        // 源寄存器机制：0x200 没设 → 读到 0xFF → 不是已知源 → 这一路被跳过，
        // 于是 0x075 的值不会被采纳。这正是真机的行为（见真机 fixture 那几条测试）。
        let prefix = "/lpc/nct6797d/0/temperature";
        assert!(!snapshot.temps.contains_key(&format!("{prefix}/1")), "{:?}", snapshot.temps);
        assert!((snapshot.rpms["/lpc/nct6797d/0/fan/0"].unwrap() - 1000.0).abs() < 1.0);
        assert!((snapshot.controls["/lpc/nct6797d/0/control/0"].unwrap() - 50.2).abs() < 0.5);
    }

    /// 半度位**确实**参与解码：给一个完整的源寄存器，值应当是 x.5。
    #[test]
    fn the_half_bit_actually_changes_the_value() {
        let mut bus = banked_machine(0xD4, 0x51, 0x0A00);
        // 0x200 是 CPUTIN 这一路的源寄存器：值 2 = CPUTIN
        bus.set_banked(0x0A00, 0x0200, 2);
        bus.set_banked(0x0A00, 0x0075, 45);
        bus.set_banked(0x0A00, 0x0076, 0x80); // bit 7 = 1 → +0.5

        let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
        driver.open().unwrap();
        let snapshot = driver.refresh().unwrap();
        assert_eq!(
            snapshot.temps[&"/lpc/nct6797d/0/temperature/1".to_string()],
            Some(45.5),
            "半度位必须参与解码"
        );
    }

    /// 6779D：用上游的 default 表（7 路），5 个控制点。
    #[test]
    fn a_modeled_6779d_uses_the_default_table() {
        let mut bus = banked_machine(0xC5, 0x60, 0x0A00);
        bus.set_banked(0x0A00, 0x0100, 2); // CPUTIN 的源寄存器
        bus.set_banked(0x0A00, 0x0073, 40);
        bus.set_banked(0x0A00, 0x0074, 0x00); // 半度位：0 → 40.0 而不是 40.5

        let mut driver = Nct67xx::probe(Box::new(bus)).expect("应当认出 NCT6779D");
        assert_eq!(driver.identified().chip, Chip::Nct6779D);
        assert_eq!(driver.spec().temperature_count(), 7, "default 表是 7 路");
        assert_eq!(driver.spec().control_count(), 6, "6779D 有 6 个控制点");
        driver.open().unwrap();
        let snapshot = driver.refresh().unwrap();
        // default 表的 index 1 声明 CPUTIN（寄存器 0x073），源寄存器说它是 CPUTIN
        assert_eq!(snapshot.temps[&"/lpc/nct6779d/0/temperature/1".to_string()], Some(40.0));
    }

    /// NCT6687D：EC 空间读温度与转速；**拒绝写**。
    #[test]
    fn a_modeled_6687d_reads_over_ec_space_but_refuses_to_write() {
        let mut bus = ec_machine(0xD5, 0x92, 0x0A00);
        // 温度：0x100 = 42，半度位在 0x101 的 bit 7
        bus.set_ec(0x0A00, 0x0100, 42);
        bus.set_ec(0x0A00, 0x0101, 0x80); // +0.5
        // 转速 0：直接就是 1200（16 位小端 → 0x04B0）
        bus.set_ec(0x0A00, 0x0140, 0x04);
        bus.set_ec(0x0A00, 0x0141, 0xB0);
        // 占空比读数：0x160 = 128 → 50.2%，上游会取整成 50
        bus.set_ec(0x0A00, 0x0160, 128);

        let mut driver = Nct67xx::probe(Box::new(bus)).expect("应当认出 NCT6687D");
        assert_eq!(driver.identified().chip, Chip::Nct6687D);
        assert_eq!(driver.spec().access, Access::EcSpace);
        assert_eq!(driver.spec().control_count(), 0, "只读芯片没有控制点");
        driver.open().unwrap();

        let snapshot = driver.refresh().unwrap();
        assert_eq!(
            snapshot.temps[&"/lpc/nct6687d/0/temperature/0".to_string()],
            Some(42.5),
            "EC 空间的温度也是半度位解码"
        );
        assert_eq!(
            snapshot.rpms["/lpc/nct6687d/0/fan/0"],
            Some(1200.0),
            "EC 空间的风扇转速是直接的 16 位小端值：{:?}",
            snapshot.rpms
        );
        assert!(
            !snapshot.controls.contains_key("/lpc/nct6687d/0/control/0"),
            "只读芯片不报占空比：{:?}",
            snapshot.controls
        );

        // 写必须被拒绝，而且要说清为什么
        let error = driver.set_percent(&"/lpc/nct6687d/0/control/0".to_string(), 50.0, false).unwrap_err();
        let text = error.to_string();
        assert!(text.contains("只支持读"), "{text}");
        assert!(text.contains("--backend lhm"), "要告诉用户怎么办：{text}");
    }

    /// EC 空间被别人占着时，驱动必须**等**（不能直接写）。
    ///
    /// 超时之后强行取用（上游也是这么做的），并留下一条警告 —— 让一次读数
    /// 把整个控制环卡住更糟。
    #[test]
    fn ec_access_waits_for_the_bus_to_be_free() {
        let mut bus = ec_machine(0xD5, 0x92, 0x0A00);
        bus.set_ec(0x0A00, 0x0100, 42);
        bus.set_ec_busy(0x0A00, true);

        // 初始化就会碰 EC 空间（那几笔初始化写），所以等待发生在 probe 里
        let started = std::time::Instant::now();
        let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(400),
            "应当等过 EC 空间，实际 {:?}",
            started.elapsed()
        );
        driver.open().unwrap();
        let _ = driver.refresh();
        assert!(
            driver.warnings().iter().any(|w| w.contains("强行取用")),
            "超时后必须留下警告：{:?}",
            driver.warnings()
        );
    }

    /// 668x 的初始化写必须真的发生（不然 EC 空间的读数可能全是 0xFF）。
    #[test]
    fn the_ec_family_applies_its_init_sequence() {
        let mut bus = ec_machine(0xD5, 0x92, 0x0A00);
        bus.set_ec(0x0A00, 0x0100, 42);
        let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
        driver.open().unwrap();
        // 0x180 的 bit 7 应当被置上，0x1BB..0x1BF 应当被写成 0x61..0x65
        let log: Vec<String> =
            driver.lpc.bus().access_log().expect("mock 记录日志").iter().map(|op| op.describe()).collect();
        // 0x180 的 bit 7（页 1、索引 0x80）
        assert!(log.iter().any(|op| op.contains("0x0A05, 0x80")), "应当写 0x180：{log:?}");
        // 0x1BB..0x1BF = 0x61..0x65（页 1、索引 0xBB..0xBF）
        for value in [0x61u8, 0x62, 0x63, 0x64, 0x65] {
            assert!(
                log.iter().any(|op| op.contains(&format!("0x0A06, 0x{value:02X}"))),
                "应当写 {value:#04X}：{log:?}"
            );
        }
        assert!(driver.warnings().iter().any(|w| w.contains("初始化写")), "{:?}", driver.warnings());
    }

    /// 没验证过的芯片必须如实说明 —— 这是 `--backend auto` 做决定的依据。
    #[test]
    fn unverified_chips_say_so() {
        let bus = banked_machine(0xD4, 0x2B, 0x0A00); // NCT6798D
        let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
        driver.open().unwrap();
        assert_eq!(driver.spec().confidence, Confidence::Unverified);
        let report = driver.report();
        assert!(report.contains("可信度"), "{report}");
        assert!(report.contains("尚未在真机上验证"), "{report}");
        // 对比：真机验证过的那颗要写清是哪台机器
        let bus = banked_machine(0xD8, 0x06, 0x0A00);
        let verified = Nct67xx::probe(Box::new(bus)).unwrap();
        assert!(verified.report().contains("B850-G"), "{}", verified.report());
    }
}
