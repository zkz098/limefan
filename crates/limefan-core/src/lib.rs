// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 领域层。
//!
//! 这个 crate 是整个项目的"心脏"，而且**刻意不依赖任何平台相关的代码**：
//! 没有 Windows API、没有 Slint、没有硬件后端。它只做三件事：
//!
//! 1. 把「温度 → 占空比」的映射（曲线）算出来；
//! 2. 把曲线输出加工成"这一 tick 应该写给硬件的百分比"（控制输出级）；
//! 3. 管理 RPM ↔ 百分比的校准表。
//!
//! 所有语义都固化在 [`docs/control-semantics.md`] 里，并由 `tests/` 下的
//! 金标准用例逐条验证。这样我们既能让从 Fan Control 迁移过来的用户得到
//! 可预期的行为，又不需要复用任何闭源实现。
//!
//! [`docs/control-semantics.md`]: https://github.com/limefan/limefan/blob/main/docs/control-semantics.md

#![forbid(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod calibration;
pub mod control;
pub mod curve;
pub mod custom;
pub mod hysteresis;
pub mod scanner;
pub mod tick;
pub mod trend;

pub use calibration::{
    Calibration, CalibrationPoint, ChannelRole, infer_channel_role, infer_role_from_name_and_rpm,
};
pub use control::{ControlConfig, ControlInput, ControlRuntime, CurveSample, Step};
pub use curve::{
    AutoConfig, CommandMode, CurveConfig, CurveInput, CurvePoint, FanCurve, FlatConfig, GraphConfig,
    LinearConfig, MixConfig, MixFunction, SyncConfig, TriggerConfig,
};
pub use custom::{CustomSensor, CustomSensorConfig};
pub use hysteresis::{Hysteresis, HysteresisConfig};
pub use scanner::{
    CalibrationAbort, CalibrationAction, CalibrationInput, CalibrationOutcome, CalibrationPhase,
    CalibrationProgress, CalibrationScanner, ScannerOptions, ValueStability,
};
pub use tick::Ticker;
pub use trend::{LinearRegressionTrend, Trend};

/// 传感器与控制器的稳定标识，例如 `/lpc/nct6687d/control/0`
/// 或 `/amdcpu/0/temperature/2`。
///
/// 这是配置文件的"主键"，也是前后端之间唯一的耦合点。命名沿用硬件监控生态
/// 的约定，因此从别的工具导入配置时可以直接复用。
pub type SensorId = String;

/// 传感器本 tick 读不到有效值时使用的哨兵值。
///
/// 硬件监控生态普遍使用一个很低的负数表示"无数据"（而不是 `0`，
/// 因为 `0 °C` 是一个合法读数）。任何 `<= INVALID_TEMP` 的值都必须被
/// 当成"缺失"处理：曲线返回 `None`，控制层随之放弃控制权。
pub const INVALID_TEMP: f32 = -999.0;

/// 一个读数是否有效。
#[inline]
#[must_use]
pub fn is_valid_reading(value: f32) -> bool {
    value.is_finite() && value > INVALID_TEMP
}

use serde::{Deserialize, Serialize};

/// 传感器种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorKind {
    /// 温度（摄氏度）
    Temperature,
    /// 转速（RPM）
    Rpm,
    /// 可写的占空比控制点（0..=100 %）
    Control,
    /// 其他（电压、功耗……）——当前不参与控制
    Other,
}

/// 配置校验中收集到的问题。校验**永不**阻止程序启动：坏配置只影响对应条目，
/// 其余部分照常工作，问题以警告形式反馈给 UI / CLI。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigIssue {
    /// 出现问题的对象（曲线名 / 控制名 / 传感器 id）
    pub subject: String,
    pub severity: Severity,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Warning,
    Error,
}

impl ConfigIssue {
    #[must_use]
    pub fn warning(subject: impl Into<String>, message: impl Into<String>) -> Self {
        Self { subject: subject.into(), severity: Severity::Warning, message: message.into() }
    }

    #[must_use]
    pub fn error(subject: impl Into<String>, message: impl Into<String>) -> Self {
        Self { subject: subject.into(), severity: Severity::Error, message: message.into() }
    }
}

impl std::fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let tag = match self.severity {
            Severity::Warning => "warning",
            Severity::Error => "error",
        };
        write!(f, "{tag}: {}: {}", self.subject, self.message)
    }
}
