// SPDX-License-Identifier: GPL-3.0-or-later
//! limefan 引擎层：硬件抽象 + 配置模型 + 1 Hz 控制环。
//!
//! 这一层不依赖 Windows，也不依赖 UI。它只做三件事：
//!
//! * 定义硬件后端必须实现的 [`Hardware`] trait；
//! * 把配置（[`LimefanConfig`]）变成运行中的曲线与控制点；
//! * 按 [`TICK`] 的节奏跑控制环并发布 [`Snapshot`]。
//!
//! 之所以把硬件抽象放在这一层而不是 core，是为了让 `limefan-core` 保持
//! 纯粹：core 只认识"温度、百分比、校准表"，不认识"传感器来自哪个寄存器"。

#![forbid(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod config;
pub mod engine;
pub mod hardware;
pub mod mock;

pub use config::{ConfigError, CurveEntry, CustomSensorEntry, LimefanConfig, SensorOverride};
pub use engine::{ControlSnapshot, Engine, EngineError, MAX_REFRESH_FAILURES, Snapshot, TICK};
pub use hardware::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo};
pub use mock::{MockAction, MockHardware};

use limefan_core::{
    CommandMode, ControlConfig, CurveConfig, CurvePoint, CustomSensorConfig, GraphConfig, HysteresisConfig,
    LinearConfig, MixFunction,
};

/// 与 [`MockHardware::typical`] 配套的示例配置。
///
/// 它刻意覆盖了大部分特性（graph/linear/mix 曲线、自定义传感器、启停百分比、
/// 步进限幅），这样 `limefan sim` 一跑起来就能看到控制层的实际行为。
#[must_use]
pub fn demo_config() -> LimefanConfig {
    LimefanConfig {
        curves: vec![
            CurveEntry {
                name: "CPU".into(),
                mode: CommandMode::Percent,
                config: CurveConfig::Graph(GraphConfig {
                    points: vec![
                        CurvePoint::new(40.0, 20.0),
                        CurvePoint::new(60.0, 45.0),
                        CurvePoint::new(70.0, 70.0),
                        CurvePoint::new(85.0, 100.0),
                    ],
                    temperature_source: "/amdcpu/0/temperature/0".into(),
                    hysteresis: HysteresisConfig::default(),
                }),
            },
            CurveEntry {
                name: "System".into(),
                mode: CommandMode::Percent,
                config: CurveConfig::Linear(LinearConfig {
                    min_temp: 35.0,
                    max_temp: 60.0,
                    min_speed: 30.0,
                    max_speed: 80.0,
                    temperature_source: "/lpc/nct6687d/temperature/0".into(),
                    hysteresis: HysteresisConfig::default(),
                }),
            },
            CurveEntry {
                name: "Case".into(),
                mode: CommandMode::Percent,
                config: CurveConfig::Mix(limefan_core::curve::MixConfig {
                    function: MixFunction::Max,
                    curves: vec!["CPU".into(), "System".into()],
                }),
            },
        ],
        controls: vec![
            ControlConfig {
                id: "/lpc/nct6687d/control/0".into(),
                name: "CPU Fan".into(),
                enabled: true,
                curve: Some("CPU".into()),
                paired_rpm: Some("/lpc/nct6687d/fan/0".into()),
                start_percent: 30.0,
                stop_percent: 20.0,
                step_up: 8.0,
                step_down: 8.0,
                ..Default::default()
            },
            ControlConfig {
                id: "/lpc/nct6687d/control/1".into(),
                name: "System Fan #1".into(),
                enabled: true,
                curve: Some("Case".into()),
                paired_rpm: Some("/lpc/nct6687d/fan/1".into()),
                start_percent: 25.0,
                stop_percent: 15.0,
                ..Default::default()
            },
        ],
        custom_sensors: vec![CustomSensorEntry {
            name: "CPU 平滑".into(),
            config: CustomSensorConfig::TimeAverage { sensor: "/amdcpu/0/temperature/0".into(), window: 5 },
        }],
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_config_validates_clean_against_typical_mock() {
        let hw = MockHardware::typical();
        let mut inventory = crate::config::HardwareInventory::default();
        for sensor in hw.sensors() {
            match sensor.kind {
                limefan_core::SensorKind::Temperature => {
                    inventory.temps.insert(sensor.id.clone());
                }
                limefan_core::SensorKind::Rpm => {
                    inventory.rpms.insert(sensor.id.clone());
                }
                _ => {}
            }
        }
        for control in hw.controls() {
            inventory.add_control(&control.id, control.paired_rpm.as_deref());
        }
        let issues = demo_config().validate(&inventory);
        let errors: Vec<_> = issues.iter().filter(|i| i.severity == limefan_core::Severity::Error).collect();
        assert!(errors.is_empty(), "demo 配置不应有错误：{errors:?}");
    }
}
