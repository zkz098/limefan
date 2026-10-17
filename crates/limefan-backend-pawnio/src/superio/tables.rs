// SPDX-License-Identifier: GPL-3.0-or-later
//! Nuvoton 各芯片的温度表。
//!
//! **本文件由脚本生成**（见 `tools/gen-nuvoton-tables.py`），不要手改 ——
//! 手抄寄存器地址是这一层最容易犯的错，而错了会得到"能跑但读数全错"的后端。
//!
//! 出处：LibreHardwareMonitor master 的 `Nct677X.cs`（MPL-2.0）。
//! 按 `docs/m2-plan.md` §2.4 的约定，上游实现**只当规格参考读**，不复制代码；
//! 这里抄的是"哪个寄存器是哪个传感器"这类硬件事实。
//!
//! 重新生成：
//!
//! ```bash
//! curl -sL -o /tmp/Nct677X.cs \
//!   https://raw.githubusercontent.com/LibreHardwareMonitor/LibreHardwareMonitor/master/\
//! LibreHardwareMonitorLib/Hardware/Motherboard/Lpc/Nct677X.cs
//! python3 tools/gen-nuvoton-tables.py > crates/limefan-backend-pawnio/src/superio/tables.rs
//! ```
//!
//! 生成之后**必须**用真机核对（`limefan hardware probe --dump-temps`）：
//! 表来自上游不等于表对这颗芯片是对的 —— NCT6701D 就是活例子
//! （0.9.6 把它归到别的组，五路读出一模一样的 60 °C）。

use super::nct67xx::{TempSource, TemperatureSpec};

/// NCT6701D：专用表（`0x491/0x490/0x492..`，单字节有符号）。**已在真机上验证。**
pub static NCT6701D_TEMPERATURES: &[TemperatureSpec] = &[
    TemperatureSpec::byte(0x0073, TempSource::Pecu(0), 0x0100, 0x0000),
    TemperatureSpec::byte(0x0491, TempSource::Cputin, 0x0000, 0x0000),
    TemperatureSpec::byte(0x0490, TempSource::Systin, 0x0000, 0x0000),
    TemperatureSpec::byte(0x0492, TempSource::Auxtin(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0493, TempSource::Auxtin(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0494, TempSource::Auxtin(2), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0495, TempSource::Auxtin(3), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0027, TempSource::Auxtin(4), 0x0621, 0x0000),
    TemperatureSpec::byte(0x0672, TempSource::Pecu(1), 0x0c27, 0x0000),
    TemperatureSpec::byte(0x0674, TempSource::PchChipCpuMax, 0x0c28, 0x0400),
    TemperatureSpec::byte(0x0676, TempSource::PchChip, 0x0c29, 0x0401),
    TemperatureSpec::byte(0x0678, TempSource::PchCpu, 0x0c2a, 0x0402),
    TemperatureSpec::byte(0x067a, TempSource::PchMch, 0x0c2b, 0x0404),
    TemperatureSpec::byte(0x0405, TempSource::AgentDimm(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0406, TempSource::AgentDimm(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0407, TempSource::AgentDimm(2), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0408, TempSource::AgentDimm(3), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0150, TempSource::SmbusMaster(0), 0x0622, 0x0000),
    TemperatureSpec::byte(0x0670, TempSource::SmbusMaster(1), 0x0c26, 0x0000),
    TemperatureSpec::byte(0x0419, TempSource::ByteTemp(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x041a, TempSource::ByteTemp(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x04f4, TempSource::PecuCal(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x04f5, TempSource::PecuCal(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::None, 0x0000, 0x0000),
    TemperatureSpec::byte(0x007b, TempSource::SpareTemp(0), 0x0900, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::SpareTemp(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0409, TempSource::None, 0x0000, 0x0000),
    TemperatureSpec::byte(0x04a2, TempSource::None, 0x0000, 0x0000),
];

/// GROUP A：NCT6791D / 6792D / 6792DA / 6793D / 6795D。半度位在 +1 的 bit 7。
pub static GROUP_A_TEMPERATURES: &[TemperatureSpec] = &[
    TemperatureSpec::half(0x0073, TempSource::Pecu(0), 0x0074, 7, 0x0100, 0x0000),
    TemperatureSpec::half(0x0075, TempSource::Cputin, 0x0076, 7, 0x0200, 0x0491),
    TemperatureSpec::half(0x0077, TempSource::Systin, 0x0078, 7, 0x0300, 0x0490),
    TemperatureSpec::half(0x0079, TempSource::Auxtin(0), 0x007a, 7, 0x0800, 0x0492),
    TemperatureSpec::half(0x007b, TempSource::Auxtin(1), 0x007c, 7, 0x0900, 0x0493),
    TemperatureSpec::half(0x007d, TempSource::Auxtin(2), 0x007e, 7, 0x0a00, 0x0494),
    TemperatureSpec::half(0x04a0, TempSource::Auxtin(3), 0x049e, 6, 0x0b00, 0x0495),
    TemperatureSpec::byte(0x0027, TempSource::Auxtin(4), 0x0621, 0x0000),
    TemperatureSpec::byte(0x0672, TempSource::Pecu(1), 0x0c27, 0x0000),
    TemperatureSpec::byte(0x0674, TempSource::PchChipCpuMax, 0x0c28, 0x0400),
    TemperatureSpec::byte(0x0676, TempSource::PchChip, 0x0c29, 0x0401),
    TemperatureSpec::byte(0x0678, TempSource::PchCpu, 0x0c2a, 0x0402),
    TemperatureSpec::byte(0x067a, TempSource::PchMch, 0x0c2b, 0x0404),
    TemperatureSpec::byte(0x0405, TempSource::AgentDimm(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0406, TempSource::AgentDimm(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0407, TempSource::AgentDimm(2), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0408, TempSource::AgentDimm(3), 0x0000, 0x0000),
    TemperatureSpec::half(0x0150, TempSource::SmbusMaster(0), 0x0151, 7, 0x0622, 0x0000),
    TemperatureSpec::byte(0x0670, TempSource::SmbusMaster(1), 0x0c26, 0x0000),
    TemperatureSpec::byte(0x0419, TempSource::ByteTemp(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x041a, TempSource::ByteTemp(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x04f4, TempSource::PecuCal(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x04f5, TempSource::PecuCal(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::None, 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::SpareTemp(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::SpareTemp(1), 0x0000, 0x0000),
];

/// GROUP B：NCT6796D / 6796DR / 6797D。
pub static GROUP_B_TEMPERATURES: &[TemperatureSpec] = &[
    TemperatureSpec::half(0x0073, TempSource::Pecu(0), 0x0074, 7, 0x0100, 0x0000),
    TemperatureSpec::half(0x0075, TempSource::Cputin, 0x0076, 7, 0x0200, 0x0491),
    TemperatureSpec::half(0x0077, TempSource::Systin, 0x0078, 7, 0x0300, 0x0490),
    TemperatureSpec::half(0x0079, TempSource::Auxtin(0), 0x007a, 7, 0x0800, 0x0492),
    TemperatureSpec::half(0x007b, TempSource::Auxtin(1), 0x007c, 7, 0x0900, 0x0493),
    TemperatureSpec::half(0x007d, TempSource::Auxtin(2), 0x007e, 7, 0x0a00, 0x0494),
    TemperatureSpec::half(0x04a0, TempSource::Auxtin(3), 0x049e, 6, 0x0b00, 0x0495),
    TemperatureSpec::byte(0x0027, TempSource::Auxtin(4), 0x0621, 0x0000),
    TemperatureSpec::half(0x0150, TempSource::SmbusMaster(0), 0x0151, 7, 0x0622, 0x0000),
    TemperatureSpec::byte(0x0670, TempSource::SmbusMaster(1), 0x0c26, 0x0000),
    TemperatureSpec::byte(0x0672, TempSource::Pecu(1), 0x0c27, 0x0000),
    TemperatureSpec::byte(0x0674, TempSource::PchChipCpuMax, 0x0c28, 0x0400),
    TemperatureSpec::byte(0x0676, TempSource::PchChip, 0x0c29, 0x0401),
    TemperatureSpec::byte(0x0678, TempSource::PchCpu, 0x0c2a, 0x0402),
    TemperatureSpec::byte(0x067a, TempSource::PchMch, 0x0c2b, 0x0404),
    TemperatureSpec::byte(0x0405, TempSource::AgentDimm(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0406, TempSource::AgentDimm(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0407, TempSource::AgentDimm(2), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0408, TempSource::AgentDimm(3), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0419, TempSource::ByteTemp(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x041a, TempSource::ByteTemp(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x04f4, TempSource::PecuCal(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x04f5, TempSource::PecuCal(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::None, 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::SpareTemp(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::SpareTemp(1), 0x0000, 0x0000),
];

/// GROUP B'：NCT6798D / 6799D（比 GROUP B 多一路 TSENSOR）。
pub static GROUP_B2_TEMPERATURES: &[TemperatureSpec] = &[
    TemperatureSpec::half(0x0073, TempSource::Pecu(0), 0x0074, 7, 0x0100, 0x0000),
    TemperatureSpec::half(0x0075, TempSource::Cputin, 0x0076, 7, 0x0200, 0x0491),
    TemperatureSpec::half(0x0077, TempSource::Systin, 0x0078, 7, 0x0300, 0x0490),
    TemperatureSpec::half(0x0079, TempSource::Auxtin(0), 0x007a, 7, 0x0800, 0x0492),
    TemperatureSpec::half(0x007b, TempSource::Auxtin(1), 0x007c, 7, 0x0900, 0x0493),
    TemperatureSpec::half(0x007d, TempSource::Auxtin(2), 0x007e, 7, 0x0a00, 0x0494),
    TemperatureSpec::half(0x04a0, TempSource::Auxtin(3), 0x049e, 6, 0x0b00, 0x0495),
    TemperatureSpec::byte(0x0027, TempSource::Auxtin(4), 0x0621, 0x0000),
    TemperatureSpec::half(0x04a2, TempSource::Tsensor, 0x04a1, 7, 0x0c00, 0x0496),
    TemperatureSpec::half(0x0150, TempSource::SmbusMaster(0), 0x0151, 7, 0x0622, 0x0000),
    TemperatureSpec::byte(0x0670, TempSource::SmbusMaster(1), 0x0c26, 0x0000),
    TemperatureSpec::byte(0x0672, TempSource::Pecu(1), 0x0c27, 0x0000),
    TemperatureSpec::byte(0x0674, TempSource::PchChipCpuMax, 0x0c28, 0x0400),
    TemperatureSpec::byte(0x0676, TempSource::PchChip, 0x0c29, 0x0401),
    TemperatureSpec::byte(0x0678, TempSource::PchCpu, 0x0c2a, 0x0402),
    TemperatureSpec::byte(0x067a, TempSource::PchMch, 0x0c2b, 0x0404),
    TemperatureSpec::byte(0x0405, TempSource::AgentDimm(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0406, TempSource::AgentDimm(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0407, TempSource::AgentDimm(2), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0408, TempSource::AgentDimm(3), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0419, TempSource::ByteTemp(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x041a, TempSource::ByteTemp(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x04f4, TempSource::PecuCal(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x04f5, TempSource::PecuCal(1), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::None, 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::SpareTemp(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::SpareTemp(1), 0x0000, 0x0000),
];

/// NCT6796DS：表很短，上游只列了 11 路。
pub static NCT6796DS_TEMPERATURES: &[TemperatureSpec] = &[
    TemperatureSpec::half(0x0073, TempSource::Cputin, 0x0074, 7, 0x0100, 0x0491),
    TemperatureSpec::half(0x0075, TempSource::Systin, 0x0076, 7, 0x0200, 0x0490),
    TemperatureSpec::half(0x0077, TempSource::Auxtin(0), 0x0078, 7, 0x0300, 0x0492),
    TemperatureSpec::half(0x0079, TempSource::Auxtin(1), 0x007a, 7, 0x0800, 0x0493),
    TemperatureSpec::half(0x007b, TempSource::Auxtin(2), 0x007c, 7, 0x0900, 0x0494),
    TemperatureSpec::half(0x007d, TempSource::Auxtin(3), 0x007e, 7, 0x0a00, 0x0495),
    TemperatureSpec::half(0x0027, TempSource::Auxtin(4), 0x0000, 4, 0x0c16, 0x0496),
    TemperatureSpec::half(0x0449, TempSource::Auxtin(5), 0x0000, 4, 0x0100, 0x04a2),
    TemperatureSpec::half(0x0150, TempSource::SmbusMaster(0), 0x0151, 7, 0x0622, 0x0000),
    TemperatureSpec::byte(0x0720, TempSource::Pecu(0), 0x0000, 0x0000),
    TemperatureSpec::byte(0x0000, TempSource::None, 0x0000, 0x0000),
];

/// NCT5585D：表更短（4 路）。
pub static NCT5585D_TEMPERATURES: &[TemperatureSpec] = &[
    TemperatureSpec::byte(0x0720, TempSource::Pecu(0), 0x0100, 0x0000),
    TemperatureSpec::half(0x0075, TempSource::Cputin, 0x0076, 7, 0x0000, 0x0073),
    TemperatureSpec::half(0x007b, TempSource::Auxtin(1), 0x007c, 7, 0x0900, 0x0493),
    TemperatureSpec::half(0x04a0, TempSource::Auxtin(3), 0x049e, 6, 0x0b00, 0x0495),
];

/// 上游的 default 表：NCT6779D 用它（7 路）。
pub static DEFAULT_TEMPERATURES: &[TemperatureSpec] = &[
    TemperatureSpec::byte(0x0027, TempSource::Pecu(0), 0x0621, 0x0000),
    TemperatureSpec::half(0x0073, TempSource::Cputin, 0x0074, 7, 0x0100, 0x0491),
    TemperatureSpec::half(0x0075, TempSource::Systin, 0x0076, 7, 0x0200, 0x0490),
    TemperatureSpec::half(0x0077, TempSource::Auxtin(0), 0x0078, 7, 0x0300, 0x0492),
    TemperatureSpec::half(0x0079, TempSource::Auxtin(1), 0x007a, 7, 0x0800, 0x0493),
    TemperatureSpec::half(0x007b, TempSource::Auxtin(2), 0x007c, 7, 0x0900, 0x0494),
    TemperatureSpec::half(0x0150, TempSource::Auxtin(3), 0x0151, 7, 0x0622, 0x0495),
];

/// NCT6683D / 6686D / 6687D：11 路，寄存器步长 2，没有源寄存器。
pub static NCT668X_TEMPERATURES: &[TemperatureSpec] = &[
    TemperatureSpec::half(0x0100, TempSource::None, 0x0101, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0102, TempSource::None, 0x0103, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0104, TempSource::None, 0x0105, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0106, TempSource::None, 0x0107, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0108, TempSource::None, 0x0109, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x010a, TempSource::None, 0x010b, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x010c, TempSource::None, 0x010d, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x010e, TempSource::None, 0x010f, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0110, TempSource::None, 0x0111, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0112, TempSource::None, 0x0113, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0114, TempSource::None, 0x0115, 7, 0x0000, 0x0000),
];

/// NCT6687DR：7 路。
pub static NCT6687DR_TEMPERATURES: &[TemperatureSpec] = &[
    TemperatureSpec::half(0x0100, TempSource::None, 0x0101, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0102, TempSource::None, 0x0103, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0104, TempSource::None, 0x0105, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0106, TempSource::None, 0x0107, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x0108, TempSource::None, 0x0109, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x010a, TempSource::None, 0x010b, 7, 0x0000, 0x0000),
    TemperatureSpec::half(0x010c, TempSource::None, 0x010d, 7, 0x0000, 0x0000),
];
