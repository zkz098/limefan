// SPDX-License-Identifier: GPL-3.0-or-later
//! 纯 Rust 后端：把 PawnIO + Super I/O 驱动装成一个 [`Hardware`]。
//!
//! 这一层只做三件事：
//!
//! 1. 打开设备（`PawnIOLib.dll` → `LpcIO` 模块 → 探测芯片）；
//! 2. 把探测结果与失败原因变成 [`HwError`] 与 `warnings()`；
//! 3. 把 [`Nct67xx`] 适配成 [`Hardware`]。
//!
//! **不含任何寄存器语义** —— 那些全在 [`crate::superio::nct67xx`] 里，
//! 也全都在 Linux 上用 `MockBus` 测过。
//!
//! # 与 LHM 后端的关系
//!
//! 两者都实现 [`Hardware`]，可以同时存在、按芯片选择、互相校验。
//! 传感器 id 刻意与 LHM 保持同一套命名（`/lpc/<芯片>/0/...`），
//! 于是换后端时配置文件里的 id 不会失效 —— 这是 `--backend auto` 能工作的前提。

use std::path::Path;
use std::sync::{Arc, Mutex};

use limefan_core::SensorId;
use limefan_engine::hardware::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo};

use crate::bus::RegisterBus;
use crate::bus::pawnio::PawnIoBus;
use crate::pawnio::device::PawnIoDevice;
use crate::pawnio::error::PawnIoError;
use crate::pawnio::ffi::{LibloadingApi, PawnIoApi};
use crate::superio::nct67xx::{Confidence, Nct67xx};

/// `--backend auto` 会选哪一个。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendChoice {
    /// 纯 Rust 后端。
    Pawnio,
    /// LHM sidecar。
    Lhm,
}

impl BackendChoice {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pawnio => "PawnIO（纯 Rust）",
            Self::Lhm => "LHM sidecar",
        }
    }
}

/// `--backend auto` 的决策结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendDecision {
    pub choice: BackendChoice,
    /// 认出来的芯片（后端没打开成功时是 `None`）。
    pub chip: Option<String>,
    /// 为什么这么选。**会原样进 `status` 的提示**，所以措辞要让用户能据此做决定。
    pub reason: String,
}

/// `--backend auto` 的决策。
///
/// 判据的顺序：
///
/// 1. **能打开纯 Rust 后端吗？** 打不开（没装驱动、没提权）就用 LHM，
///    并把失败原因原样带出去 —— 用户看到"打不开"和看到"没提权"是两件事。
/// 2. **这颗芯片的表验证过吗？** 验证过就用它。
/// 3. **没验证过就先用 LHM**，并说明可以强制。这一条是真机上踩出来的教训：
///    LHM 0.9.6 对 NCT6701D 用错了寄存器表（五路读出一模一样的 60 °C），
///    而"表来自上游"并不等于"表对这颗芯片是对的"。宁可先用经过验证的那条路。
/// 4. **只支持读的芯片**（NCT668x）也用 LHM —— 不能控的后端帮不上忙。
///
/// 这个函数会**真的打开一次硬件**（只读探测，不写任何寄存器）。
#[must_use]
pub fn decide_backend() -> BackendDecision {
    let mut hardware = PawnioHardware::new();
    if let Err(error) = hardware.open() {
        return BackendDecision {
            choice: BackendChoice::Lhm,
            chip: None,
            reason: format!("纯 Rust 后端打不开（{error}），改用 LHM"),
        };
    }
    let chip = hardware.chip().map(str::to_string);
    match hardware.confidence() {
        Some(Confidence::Verified(machine)) => BackendDecision {
            choice: BackendChoice::Pawnio,
            chip,
            reason: format!("纯 Rust 后端可用，而且这颗芯片的寄存器表在 {machine} 上验证过"),
        },
        Some(Confidence::Unverified) => BackendDecision {
            choice: BackendChoice::Lhm,
            chip,
            reason: "纯 Rust 后端能认出这颗芯片，但它的寄存器表还没在真机上验证过，\
                     先用 LHM；想强制用纯 Rust 后端就加 --backend pawnio"
                .to_string(),
        },
        Some(Confidence::ReadOnly(why)) => BackendDecision {
            choice: BackendChoice::Lhm,
            chip,
            reason: format!("纯 Rust 后端对这颗芯片只支持读（{why}），控制交给 LHM"),
        },
        None => BackendDecision {
            choice: BackendChoice::Lhm,
            chip,
            reason: "纯 Rust 后端认不出这颗芯片，用 LHM".to_string(),
        },
    }
}

/// 后端名。会出现在 `status` 与日志里。
pub const BACKEND_NAME: &str = "PawnIO (纯 Rust)";

/// 纯 Rust 的 Super I/O 后端。
pub struct PawnioHardware {
    /// 打开成功的驱动。`None` = 还没打开或打开失败。
    inner: Option<Nct67xx>,
    /// 驱动库路径（诊断用）。
    library: Option<String>,
    /// 打开过程中的提示（没装驱动、芯片不支持、IO 空间锁……）。
    warnings: Vec<String>,
    /// 打开失败了：把原因留着，`refresh` 时继续报同一个错。
    failure: Option<String>,
    /// 正在录制探测过程时：元信息 + 共享缓冲。
    recording: Option<(crate::bus::fixture::FixtureHeader, Arc<Mutex<Vec<crate::bus::BusOp>>>)>,
}

impl std::fmt::Debug for PawnioHardware {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PawnioHardware")
            .field("open", &self.inner.is_some())
            .field("library", &self.library)
            .field("failure", &self.failure)
            .finish()
    }
}

impl Default for PawnioHardware {
    fn default() -> Self {
        Self::new()
    }
}

impl PawnioHardware {
    /// 建一个还没打开的后端。
    #[must_use]
    pub fn new() -> Self {
        Self { inner: None, library: None, warnings: Vec::new(), failure: None, recording: None }
    }

    /// 直接用一条现成的总线（测试与 fixture 回放用）。
    ///
    /// 不碰真硬件 —— 这是 fixture 回放能跑在 CI 里的原因。
    #[must_use]
    pub fn from_bus(bus: Box<dyn RegisterBus>) -> Self {
        let mut this = Self::new();
        match Nct67xx::probe(bus) {
            Ok(mut driver) => {
                // 枚举传感器之前必须先确定"哪一路温度是活的"
                if let Err(error) = driver.open() {
                    this.failure = Some(error.to_string());
                    return this;
                }
                this.warnings.extend(driver.warnings().iter().cloned());
                this.inner = Some(driver);
            }
            Err(error) => this.failure = Some(error.to_string()),
        }
        this
    }

    /// 认出来的芯片名（诊断用）。
    #[must_use]
    pub fn chip(&self) -> Option<&str> {
        self.inner.as_ref().map(|driver| driver.identified().chip.display_name())
    }

    /// 驱动库路径。
    #[must_use]
    pub fn library_path(&self) -> Option<&str> {
        self.library.as_deref()
    }

    /// 打开失败的原因。
    #[must_use]
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    /// 底层驱动（诊断用）。
    #[must_use]
    pub const fn driver(&self) -> Option<&Nct67xx> {
        self.inner.as_ref()
    }

    /// 这颗芯片的驱动可信度（`--backend auto` 的依据）。
    #[must_use]
    pub fn confidence(&self) -> Option<Confidence> {
        self.inner.as_ref().map(|driver| driver.spec().confidence)
    }

    /// 芯片短名（传感器 id 里用的那个，例如 `nct6701d`）。
    #[must_use]
    pub fn chip_id_name(&self) -> Option<&str> {
        self.inner.as_ref().map(|driver| driver.identified().chip.name())
    }

    /// 温度通道的读数寄存器（诊断用，见 [`Nct67xx::temperature_registers`]）。
    #[must_use]
    pub fn temperature_registers(&self) -> Vec<(usize, u16)> {
        self.inner.as_ref().map(Nct67xx::temperature_registers).unwrap_or_default()
    }

    /// 底层驱动（需要读寄存器等可变操作时用）。
    pub fn driver_mut(&mut self) -> Option<&mut Nct67xx> {
        self.inner.as_mut()
    }

    /// 打开，并把**探测过程的寄存器对话**录下来。
    ///
    /// 这是 HIL（硬件在环）录制的入口：真机上录一份 fixture，之后 CI 里回放它，
    /// 就得到了"这块芯片的驱动没有被改坏"的回归测试 —— 而 CI 不需要那块主板。
    pub fn open_recording(&mut self, header: crate::bus::fixture::FixtureHeader) -> Result<(), HwError> {
        self.recording = Some((header, Arc::new(Mutex::new(Vec::new()))));
        match self.open() {
            Ok(()) => Ok(()),
            Err(error) => {
                self.recording = None;
                Err(error)
            }
        }
    }

    /// 取走录下来的 fixture（取过就没了）。没在录制时返回 `None`。
    pub fn take_fixture(&mut self) -> Option<crate::bus::fixture::Fixture> {
        let (header, sink) = self.recording.take()?;
        let ops = sink.lock().map(|ops| ops.clone()).unwrap_or_default();
        Some(crate::bus::fixture::Fixture::new(header, ops))
    }

    fn require(&self) -> Result<&Nct67xx, HwError> {
        match (&self.inner, &self.failure) {
            (Some(driver), _) => Ok(driver),
            (None, Some(reason)) => Err(HwError::Backend(format!("PawnIO 后端不可用：{reason}"))),
            (None, None) => Err(HwError::NotOpen),
        }
    }

    fn require_mut(&mut self) -> Result<&mut Nct67xx, HwError> {
        if let Some(reason) = self.failure.clone()
            && self.inner.is_none()
        {
            return Err(HwError::Backend(format!("PawnIO 后端不可用：{reason}")));
        }
        self.inner.as_mut().ok_or(HwError::NotOpen)
    }
}

impl Hardware for PawnioHardware {
    fn name(&self) -> &str {
        BACKEND_NAME
    }

    fn open(&mut self) -> Result<(), HwError> {
        if self.inner.is_some() {
            return Ok(());
        }

        // 1) 优先**直接对设备对象说话**：不需要 PawnIOLib.dll，也就没有
        //    "DLL 不在 PATH 里"这一类问题（真机上第一次跑就是这样失败的）。
        let api: Box<dyn PawnIoApi> = match crate::pawnio::device_ioctl::DeviceApi::open() {
            Ok(api) => {
                self.library = Some(api.path().to_string());
                self.warnings.push(format!("直接打开设备对象：{}", api.path()));
                Box::new(api)
            }
            Err(device_error) => {
                // 设备打不开：可能是没提权、也可能驱动没装。退回 DLL 再试一次
                // （DLL 自己也是开同一个设备，但它能给出更具体的错误）。
                match LibloadingApi::load(None) {
                    Ok(api) => {
                        self.library = Some(api.path().to_string());
                        self.warnings.push(format!(
                            "打开设备对象失败（{device_error}），改用 PawnIOLib.dll：{}",
                            api.path()
                        ));
                        Box::new(api)
                    }
                    Err(library_error) => {
                        // 两条路都不通：把**两个**原因都留下 —— 只说一个会误导
                        // （例如"找不到 DLL"其实是因为没提权打开设备）。
                        // 两条路都不通：把**两个**原因都留下 —— 只说一个会误导
                        // （例如"找不到 DLL"其实是因为没提权打开设备）。
                        // 不再加前缀：`device_error` / `library_error` 自己已经说清了。
                        let text = format!(
                            "{device_error}；另外也加载不了 {}：{library_error}",
                            crate::pawnio::ffi::DEFAULT_LIBRARY
                        );
                        self.failure = Some(text.clone());
                        self.warnings.push(text.clone());
                        return Err(HwError::Backend(text));
                    }
                }
            }
        };

        // 2) 打开执行器并加载 LpcIO 模块
        let device = match PawnIoDevice::open(api) {
            Ok(device) => device,
            Err(error) => {
                let text = error.to_string();
                self.failure = Some(text.clone());
                self.warnings.push(text.clone());
                return Err(HwError::Backend(text));
            }
        };
        let version = device.version().unwrap_or((0, 0, 0));
        if version != (0, 0, 0) {
            self.warnings.push(format!("PawnIO {}.{}.{}", version.0, version.1, version.2));
        }
        let bus = match PawnIoBus::open(device) {
            Ok(bus) => bus,
            Err(error) => {
                let text = error.to_string();
                self.failure = Some(text.clone());
                self.warnings.push(text.clone());
                return Err(HwError::Backend(text));
            }
        };

        // 3) 探测芯片（正在录制时，总线外面套一层 Recorder）
        let bus: Box<dyn RegisterBus> = match &self.recording {
            Some((_, sink)) => Box::new(crate::bus::fixture::Recorder::with_sink(bus, Arc::clone(sink))),
            None => Box::new(bus),
        };
        match Nct67xx::probe(bus) {
            Ok(mut driver) => {
                // 枚举传感器之前必须先把"哪一路温度是活的"确定下来
                driver.open()?;
                self.warnings.extend(driver.warnings().iter().cloned());
                self.warnings.push(format!(
                    "芯片：{}，运行时基址 {:#06X}",
                    driver.identified().describe(),
                    driver.base()
                ));
                self.inner = Some(driver);
                self.failure = None;
                Ok(())
            }
            Err(error) => {
                let text = error.to_string();
                self.failure = Some(text.clone());
                self.warnings.push(format!("{text}；请用 `--backend lhm`"));
                Err(HwError::Backend(text))
            }
        }
    }

    fn close(&mut self) {
        if let Some(mut driver) = self.inner.take() {
            driver.close();
        }
    }

    fn sensors(&self) -> Vec<SensorInfo> {
        self.inner.as_ref().map(Nct67xx::sensors).unwrap_or_default()
    }

    fn controls(&self) -> Vec<ControlInfo> {
        self.inner.as_ref().map(Nct67xx::controls).unwrap_or_default()
    }

    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        // 先确认可用（借用检查：先读 failure，再可变借用）
        self.require()?;
        self.require_mut()?.refresh()
    }

    fn set_percent(&mut self, id: &SensorId, percent: f32, force: bool) -> Result<(), HwError> {
        if !percent.is_finite() {
            return Err(HwError::Unsupported(format!("{percent} 不是合法的占空比")));
        }
        self.require_mut()?.set_percent(id, percent, force)
    }

    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError> {
        self.require_mut()?.restore_default(id)
    }

    fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn report(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("后端：{BACKEND_NAME}\n"));
        if let Some(library) = &self.library {
            out.push_str(&format!("驱动库：{library}\n"));
        }
        match &self.inner {
            Some(driver) => out.push_str(&driver.report()),
            None => out.push_str(&format!("未打开：{}\n", self.failure.as_deref().unwrap_or("（还没打开）"))),
        }
        out
    }
}

/// `(major << 16) | (minor << 8) | patch` → `2.2.0`。
#[must_use]
pub fn format_version(raw: u32) -> String {
    format!("{}.{}.{}", (raw >> 16) & 0xFF, (raw >> 8) & 0xFF, raw & 0xFF)
}

/// 这个后端在这台机器上可用吗（用于 `--backend auto` 的探测）。
///
/// 只做"能不能打开"，不做任何写操作。
#[must_use]
pub fn is_available() -> bool {
    if Path::new(crate::pawnio::ffi::DEFAULT_LIBRARY).exists() {
        return true;
    }
    // 驱动库通常在 %ProgramFiles%\PawnIO 并加进了 PATH；这里只判断
    // "加载能不能成功"，交给调用方处理错误。
    LibloadingApi::load(None).is_ok()
}

/// 把 PawnIO 的错误翻译成后端错误（供 CLI 直接使用）。
impl From<PawnIoError> for HwError {
    fn from(error: PawnIoError) -> Self {
        Self::Backend(error.to_string())
    }
}
