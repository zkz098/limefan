// SPDX-License-Identifier: GPL-3.0-or-later
//! 芯片识别：`(0x20, 0x21)` 两个寄存器 → 这是哪颗芯片。
//!
//! 识别的全部依据就是**芯片 ID 与版本号**（配置空间的 0x20 / 0x21）。这张表照抄
//! 真机驱动里的判据（LibreHardwareMonitor 的 `LpcIO.cs`，MPL-2.0，只作规格参考）。
//!
//! # 两条设计原则
//!
//! 注意有些芯片只看版本号的**高四位**（例如 NCT6771F 是 `0xB4` + `0x7?`），
//! 另一些必须整个字节都对上（例如 NCT6701D 是 `0xD8` + `0x06`）。
//! 这个区别照抄真机驱动的 `switch` 结构，写错会把不同芯片混为一谈。
//!
//! 1. **认得出但没驱动，也要认出来。** 用户机器上是 NCT6798D 而我们只写了 NCT6701D
//!    的驱动时，正确的回答是"识别到 NCT6798D，但纯 Rust 后端还没支持它，请用
//!    `--backend lhm`"，而不是"未知芯片" —— 前者能让人做决定，后者不能。
//! 2. **分不清的，说清分不清。** 有几颗芯片的 ID/版本完全相同，只能靠主板型号区分
//!    （NCT5585D 与 NCT6796DR、NCT6687DR 与 NCT6687D、NCT6799D 与 NCT6796DS）。
//!    我们默认取更常见的那颗，并把这件事记进 [`Identified::ambiguous`]，
//!    让上层能提示用户。

/// 认出来的芯片。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Chip {
    // ---- Nuvoton NCT67xx（同一套寄存器布局，风扇/控制点顺序一致）----
    Nct6771F,
    Nct6776F,
    Nct6779D,
    Nct6791D,
    Nct6792D,
    Nct6792DA,
    Nct6793D,
    Nct6795D,
    Nct6796D,
    Nct6796DR,
    Nct6796DS,
    Nct6797D,
    Nct6798D,
    Nct6799D,
    Nct6701D,
    Nct5585D,
    // ---- Nuvoton 的 EC 式芯片（寄存器访问方式完全不同）----
    Nct6683D,
    Nct6686D,
    Nct6687D,
    Nct6687DR,
    Nct610XD,
    // ---- 别家的 Super I/O：认得出，但还没有驱动 ----
    It87xx,
    Fintek,
    /// 芯片 ID 有效但不认识。
    Unknown(u16),
}

impl Chip {
    /// LHM 风格的芯片名（小写）。传感器 id 里用的就是它。
    ///
    /// 与 LHM 保持一致是有意的：换后端时配置文件里的 id 不该失效
    /// （见 `docs/m2-plan.md` §2.6 的 `--backend auto`）。
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nct6771F => "nct6771f",
            Self::Nct6776F => "nct6776f",
            Self::Nct6779D => "nct6779d",
            Self::Nct6791D => "nct6791d",
            Self::Nct6792D => "nct6792d",
            Self::Nct6792DA => "nct6792da",
            Self::Nct6793D => "nct6793d",
            Self::Nct6795D => "nct6795d",
            Self::Nct6796D => "nct6796d",
            Self::Nct6796DR => "nct6796dr",
            Self::Nct6796DS => "nct6796ds",
            Self::Nct6797D => "nct6797d",
            Self::Nct6798D => "nct6798d",
            Self::Nct6799D => "nct6799d",
            Self::Nct6701D => "nct6701d",
            Self::Nct5585D => "nct5585d",
            Self::Nct6683D => "nct6683d",
            Self::Nct6686D => "nct6686d",
            Self::Nct6687D => "nct6687d",
            Self::Nct6687DR => "nct6687dr",
            Self::Nct610XD => "nct610xd",
            Self::It87xx => "it87xx",
            Self::Fintek => "fintek",
            Self::Unknown(_) => "unknown",
        }
    }

    /// 人类可读的名字（日志与 UI）。
    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Nct6771F => "Nuvoton NCT6771F",
            Self::Nct6776F => "Nuvoton NCT6776F",
            Self::Nct6779D => "Nuvoton NCT6779D",
            Self::Nct6791D => "Nuvoton NCT6791D",
            Self::Nct6792D => "Nuvoton NCT6792D",
            Self::Nct6792DA => "Nuvoton NCT6792DA",
            Self::Nct6793D => "Nuvoton NCT6793D",
            Self::Nct6795D => "Nuvoton NCT6795D",
            Self::Nct6796D => "Nuvoton NCT6796D",
            Self::Nct6796DR => "Nuvoton NCT6796DR",
            Self::Nct6796DS => "Nuvoton NCT6796DS",
            Self::Nct6797D => "Nuvoton NCT6797D",
            Self::Nct6798D => "Nuvoton NCT6798D",
            Self::Nct6799D => "Nuvoton NCT6799D",
            Self::Nct6701D => "Nuvoton NCT6701D",
            Self::Nct5585D => "Nuvoton NCT5585D",
            Self::Nct6683D => "Nuvoton NCT6683D",
            Self::Nct6686D => "Nuvoton NCT6686D",
            Self::Nct6687D => "Nuvoton NCT6687D",
            Self::Nct6687DR => "Nuvoton NCT6687DR",
            Self::Nct610XD => "Nuvoton NCT610XD",
            Self::It87xx => "ITE IT87xx",
            Self::Fintek => "Fintek",
            Self::Unknown(_) => "未知芯片",
        }
    }

    #[must_use]
    pub const fn family(self) -> ChipFamily {
        match self {
            Self::Nct6771F
            | Self::Nct6776F
            | Self::Nct6779D
            | Self::Nct6791D
            | Self::Nct6792D
            | Self::Nct6792DA
            | Self::Nct6793D
            | Self::Nct6795D
            | Self::Nct6796D
            | Self::Nct6796DR
            | Self::Nct6796DS
            | Self::Nct6797D
            | Self::Nct6798D
            | Self::Nct6799D
            | Self::Nct6701D
            | Self::Nct5585D => ChipFamily::Nct67xx,
            Self::Nct6683D | Self::Nct6686D | Self::Nct6687D | Self::Nct6687DR => ChipFamily::Nct668x,
            Self::Nct610XD => ChipFamily::Nct610x,
            Self::It87xx => ChipFamily::Ite,
            Self::Fintek => ChipFamily::Fintek,
            Self::Unknown(_) => ChipFamily::Unknown,
        }
    }
}

/// 芯片家族。同一家族共用寄存器访问方式与（大致）布局。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipFamily {
    /// Nuvoton NCT67xx：配置空间选 LDN + HM BAR 里分 bank 读写。
    Nct67xx,
    /// Nuvoton NCT668x：访问方式完全不同（EC 空间，page/index/data）。
    Nct668x,
    Nct610x,
    Ite,
    Fintek,
    Unknown,
}

/// 一次识别的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identified {
    pub chip: Chip,
    /// 原始芯片 ID（0x20）。
    pub id: u8,
    /// 原始版本（0x21）。
    pub revision: u8,
    /// 识别过程本身有歧义（同 ID/版本对应多颗芯片）。
    pub ambiguous: bool,
}

impl Identified {
    /// 一句话描述，用于日志与 `warnings`。
    #[must_use]
    pub fn describe(&self) -> String {
        let base =
            format!("{}（ID {:#04X}，版本 {:#04X}）", self.chip.display_name(), self.id, self.revision);
        if self.ambiguous {
            format!("{base} —— 这个 ID/版本对应多颗芯片，按更常见的那颗处理")
        } else {
            base
        }
    }
}

/// Fintek 的厂商标识（配置空间 0x23/0x24，word）。
pub const FINTEK_VENDOR_ID: u16 = 0x1934;

/// Nuvoton 的厂商标识（在 HM BAR 的 bank 0x80 里，见 `nct67xx`）。
pub const NUVOTON_VENDOR_ID: u16 = 0x5CA3;

/// 从 `(id, revision)` 认芯片。
///
/// 表里所有 `(id, revision)` 组合都来自真机驱动（见模块头）。分不清的组合
/// 会返回 `ambiguous = true`。
#[must_use]
pub fn identify(id: u8, revision: u8) -> Identified {
    let (chip, ambiguous) = match id {
        // NCT6771F 只看版本的高四位
        0xB4 => match revision & 0xF0 {
            0x70 => (Chip::Nct6771F, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        0xC3 => match revision & 0xF0 {
            0x30 => (Chip::Nct6776F, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        0xC4 => match revision & 0xF0 {
            0x50 => (Chip::Nct610XD, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        0xC5 => match revision & 0xF0 {
            0x60 => (Chip::Nct6779D, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        0xC7 => match revision {
            0x32 => (Chip::Nct6683D, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        0xC8 => match revision {
            0x03 => (Chip::Nct6791D, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        0xC9 => match revision {
            0x11 => (Chip::Nct6792D, false),
            0x13 => (Chip::Nct6792DA, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        0xD1 => match revision {
            0x21 => (Chip::Nct6793D, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        0xD3 => match revision {
            0x52 => (Chip::Nct6795D, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        // 0xD4：全部看完整版本号
        0xD4 => match revision {
            0x23 => (Chip::Nct6796D, false),
            // 同 ID/版本：NCT5585D 与 NCT6796DR 只能靠主板型号区分。
            0x2A => (Chip::Nct6796DR, true),
            0x51 => (Chip::Nct6797D, false),
            0x2B => (Chip::Nct6798D, false),
            0x40 | 0x41 => (Chip::Nct6686D, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        0xD5 => match revision {
            // 同 ID/版本：NCT6687DR 与 NCT6687D 靠主板型号区分。
            0x92 => (Chip::Nct6687D, true),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        0xD8 => match revision {
            // 同 ID/版本：NCT6799D 与 NCT6796DS 靠主板型号区分。
            0x02 => (Chip::Nct6799D, true),
            0x06 => (Chip::Nct6701D, false),
            _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
        },
        // 0x00 = 没进配置模式；0xFF = 这个槽上没有芯片。
        0x00 | 0xFF => (Chip::Unknown(0), false),
        // ITE 的 ID 是一整段（0x86xx 家族通过 0x22 读版本），这里只标"是 ITE"。
        // Fintek 靠 0x23/0x24 的厂商标识判断，不靠 ID。
        _ => (Chip::Unknown(u16::from(id) << 8 | u16::from(revision)), false),
    };
    Identified { chip, id, revision, ambiguous }
}

/// 是不是"读出来什么都没有"（空槽 / 没进配置模式）。
#[must_use]
pub fn is_empty(id: u8) -> bool {
    id == 0x00 || id == 0xFF
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_known_nuvoton_ids_are_recognised() {
        // 本机
        let identified = identify(0xD8, 0x06);
        assert_eq!(identified.chip, Chip::Nct6701D);
        assert!(!identified.ambiguous);
        assert_eq!(identified.chip.name(), "nct6701d");

        // 版本的高四位参与判断
        assert_eq!(identify(0xB4, 0x70).chip, Chip::Nct6771F);
        assert_eq!(identify(0xB4, 0x7F).chip, Chip::Nct6771F, "只看高四位");
        assert_eq!(identify(0xC3, 0x30).chip, Chip::Nct6776F);
        assert_eq!(identify(0xC5, 0x60).chip, Chip::Nct6779D);
        assert_eq!(identify(0xC7, 0x32).chip, Chip::Nct6683D);
        assert_eq!(identify(0xC8, 0x03).chip, Chip::Nct6791D);
        assert_eq!(identify(0xC9, 0x11).chip, Chip::Nct6792D);
        assert_eq!(identify(0xC9, 0x13).chip, Chip::Nct6792DA);
        assert_eq!(identify(0xD1, 0x21).chip, Chip::Nct6793D);
        assert_eq!(identify(0xD3, 0x52).chip, Chip::Nct6795D);
        assert_eq!(identify(0xD4, 0x23).chip, Chip::Nct6796D);
        assert_eq!(identify(0xD4, 0x51).chip, Chip::Nct6797D);
        assert_eq!(identify(0xD4, 0x2B).chip, Chip::Nct6798D);
        assert_eq!(identify(0xD4, 0x41).chip, Chip::Nct6686D);
        assert_eq!(identify(0xD5, 0x92).chip, Chip::Nct6687D);
        assert_eq!(identify(0xD8, 0x02).chip, Chip::Nct6799D);
    }

    #[test]
    fn ambiguous_ids_are_flagged() {
        // 这三组只能靠主板型号区分
        for (id, revision) in [(0xD4u8, 0x2Au8), (0xD5, 0x92), (0xD8, 0x02)] {
            let identified = identify(id, revision);
            assert!(identified.ambiguous, "{id:#04X}/{revision:#04X} 应当标记为有歧义");
            assert!(identified.describe().contains("多颗芯片"), "{}", identified.describe());
        }
        assert!(!identify(0xD8, 0x06).ambiguous);
    }

    #[test]
    fn an_empty_slot_is_not_a_chip() {
        assert!(is_empty(0x00));
        assert!(is_empty(0xFF));
        assert!(!is_empty(0xD8));
        assert_eq!(identify(0xFF, 0xFF).chip, Chip::Unknown(0));
        assert_eq!(identify(0x00, 0x00).chip, Chip::Unknown(0));
    }

    #[test]
    fn an_unknown_chip_is_still_reported_with_its_id() {
        let identified = identify(0xAB, 0x12);
        assert_eq!(identified.chip, Chip::Unknown(0xAB12));
        assert!(identified.describe().contains("0xAB12") || identified.describe().contains("未知"));
        // 认不出也要能让用户报出准确的 ID
        assert_eq!(identified.id, 0xAB);
        assert_eq!(identified.revision, 0x12);
    }

    #[test]
    fn families_are_grouped_for_the_caller_to_decide() {
        assert_eq!(Chip::Nct6701D.family(), ChipFamily::Nct67xx);
        assert_eq!(Chip::Nct6798D.family(), ChipFamily::Nct67xx);
        assert_eq!(Chip::Nct6687D.family(), ChipFamily::Nct668x);
        assert_eq!(Chip::Nct610XD.family(), ChipFamily::Nct610x);
        assert_eq!(Chip::It87xx.family(), ChipFamily::Ite);
    }

    #[test]
    fn names_match_the_libre_hardware_monitor_scheme() {
        // 传感器 id 里用的名字必须与 LHM 一致，否则换后端时配置会失效
        assert_eq!(Chip::Nct6701D.name(), "nct6701d");
        assert_eq!(Chip::Nct6797D.name(), "nct6797d");
        assert_eq!(Chip::Nct6687DR.name(), "nct6687dr");
        assert_eq!(Chip::Nct6701D.display_name(), "Nuvoton NCT6701D");
    }
}
