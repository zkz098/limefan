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

mod specs;

pub use specs::*;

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
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "family_tests.rs"]
mod family_tests;
