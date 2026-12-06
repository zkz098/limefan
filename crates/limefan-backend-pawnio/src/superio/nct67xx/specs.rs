// SPDX-License-Identifier: GPL-3.0-or-later
//! NCT67xx 芯片寄存器规格表与解码定义。

use crate::superio::chip::Chip;
use crate::superio::tables;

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
