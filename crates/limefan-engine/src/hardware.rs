// SPDX-License-Identifier: GPL-3.0-or-later
//! 硬件抽象层。
//!
//! 引擎只认这一个 trait，因此同一套控制逻辑可以驱动：
//!
//! * LibreHardwareMonitor sidecar（M1，覆盖所有芯片，但不是纯 Rust）；
//! * 自研 PawnIO 后端（M2，纯 Rust，覆盖率逐步逼近）；
//! * 测试用的 mock（本 crate 自带）；
//! * 未来的 Linux hwmon / macOS SMC。
//!
//! 采样是**快照式**的：一次 `refresh()` 拿到本 tick 的全部读数。这样 mock
//! 实现只需要几十行，HIL 测试可以直接录制/回放快照序列，引擎也永远不需要
//! 知道某个温度是从哪个寄存器里读出来的。

use std::collections::BTreeMap;

use limefan_core::{SensorId, SensorKind};
use serde::{Deserialize, Serialize};

/// 硬件错误。任何一次采样失败都只影响本 tick，不应该让进程退出。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HwError {
    #[error("backend not open")]
    NotOpen,
    #[error("unknown sensor: {0}")]
    UnknownSensor(SensorId),
    #[error("operation not supported: {0}")]
    Unsupported(String),
    #[error("backend failure: {0}")]
    Backend(String),
}

/// 一次采样得到的全部读数。
///
/// `None` 表示"本 tick 读不到"，而不是"值是 0"。这一点很重要：`0 °C` 是合法
/// 读数，而读不到必须让曲线放弃输出。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HwSnapshot {
    pub temps: BTreeMap<SensorId, Option<f32>>,
    pub rpms: BTreeMap<SensorId, Option<f32>>,
    /// 硬件**报告**的当前占空比。
    pub controls: BTreeMap<SensorId, Option<f32>>,
}

impl HwSnapshot {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.temps.is_empty() && self.rpms.is_empty() && self.controls.is_empty()
    }
}

/// 一个只读传感器的描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensorInfo {
    pub id: SensorId,
    pub name: String,
    /// 来源（后端名 / 硬件名），用于群组显示。
    pub origin: String,
    pub kind: SensorKind,
}

/// 一个可控风扇的描述。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlInfo {
    pub id: SensorId,
    pub name: String,
    pub origin: String,
    /// 配对的转速传感器。
    pub paired_rpm: Option<SensorId>,
    /// 是否支持交还固件（用于 zero-RPM）。
    pub supports_restore: bool,
}

/// 从后端的清单构造 [`limefan_config::HardwareInventory`]。
///
/// 引擎构造与配置校验都用它，避免"校验时看到的硬件"和"运行时看到的硬件"不一致。
/// 取的是 `open` 之前的静态清单，因此可以在打开硬件之前先校验配置。
#[must_use]
pub fn inventory_of(hardware: &dyn Hardware) -> limefan_config::HardwareInventory {
    let mut inventory = limefan_config::HardwareInventory::default();
    for sensor in hardware.sensors() {
        match sensor.kind {
            SensorKind::Temperature => inventory.add_temperature(&sensor.id),
            SensorKind::Rpm => inventory.add_rpm(&sensor.id),
            _ => {}
        }
    }
    for control in hardware.controls() {
        inventory.add_control(&control.id, control.paired_rpm.as_deref());
    }
    inventory
}

/// 硬件后端。
/// `Box<dyn Hardware>` 自己也是 `Hardware`。
///
/// 组合后端时必需：`DryRunHardware<Box<dyn Hardware>>`、`CompositeHardware` 里
/// 放一个装箱的后端，都要求这一条。没有它就只能一路用泛型参数，
/// 而"后端"这个概念本来就该是可替换的。
impl<H: Hardware + ?Sized> Hardware for Box<H> {
    fn name(&self) -> &str {
        (**self).name()
    }
    fn open(&mut self) -> Result<(), HwError> {
        (**self).open()
    }
    fn close(&mut self) {
        (**self).close();
    }
    fn sensors(&self) -> Vec<SensorInfo> {
        (**self).sensors()
    }
    fn controls(&self) -> Vec<ControlInfo> {
        (**self).controls()
    }
    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        (**self).refresh()
    }
    fn set_percent(&mut self, id: &SensorId, percent: f32, force: bool) -> Result<(), HwError> {
        (**self).set_percent(id, percent, force)
    }
    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError> {
        (**self).restore_default(id)
    }
    fn warnings(&self) -> &[String] {
        (**self).warnings()
    }
    fn report(&self) -> String {
        (**self).report()
    }
}

pub trait Hardware: Send + std::fmt::Debug {
    /// 后端名，用于日志与 UI 分组。
    fn name(&self) -> &str;

    fn open(&mut self) -> Result<(), HwError>;

    fn close(&mut self);

    /// 当前可用的只读传感器。
    fn sensors(&self) -> Vec<SensorInfo>;

    /// 当前可用的控制点。
    fn controls(&self) -> Vec<ControlInfo>;

    /// 采样一次。
    fn refresh(&mut self) -> Result<HwSnapshot, HwError>;

    /// 写占空比。实现方负责 clamp 与量化（例如 8 位 PWM 的 1/255 误差）。
    ///
    /// `force = true` 时，必须保证产生一次真实的寄存器写——即使这个值与
    /// 硬件缓存的上一次写值相同。典型做法是先写 `percent ± 1` 再写目标值。
    fn set_percent(&mut self, id: &SensorId, percent: f32, force: bool) -> Result<(), HwError>;

    /// 交还固件缺省（BIOS 曲线 / GPU 的 zero-RPM 自动模式）。
    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError>;

    /// 后端在启动时发现的、需要让用户知道的问题。
    ///
    /// 例如 "PawnIO 未安装"、"主板传感器一个都没有"。LHM 的失败是静默的，
    /// 这个通道是把它们送到 UI 的唯一途径 —— 否则用户只会看到"少了一堆传感器"
    /// 而不知道为什么。
    fn warnings(&self) -> &[String] {
        &[]
    }

    /// 设备本身可用吗（驱动装了、提权了）？
    ///
    /// 与 `warnings()` 的区别：那是给人看的文字，这是给**程序**看的信号。
    /// 监督者要靠它区分两种情况：
    ///
    /// * 进程起来了但设备不可用（没装 PawnIO / 没提权）→ **重启多少次都没用**，
    ///   不该反复重启刷日志；
    /// * 进程死了（设备本来是好的）→ 该重启。
    ///
    /// 默认 `true`：只有明确知道设备不可用的后端才需要覆盖。
    fn device_ready(&self) -> bool {
        true
    }

    /// 诊断报告，"导出硬件报告"用。
    fn report(&self) -> String {
        String::new()
    }
}
