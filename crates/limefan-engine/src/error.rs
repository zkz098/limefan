// SPDX-License-Identifier: GPL-3.0-or-later
//! 引擎错误类型。

use crate::hardware::HwError;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("hardware error: {0}")]
    Hardware(#[from] HwError),
    #[error("config error: {0}")]
    Config(#[from] limefan_config::ConfigError),
    #[error("没有这个控制点：{0}")]
    UnknownControl(String),
    #[error("控制点 {control} 没有配对的转速传感器，无法校准")]
    NoPairedSensor { control: String },
    #[error("已经有一个校准任务在进行中")]
    CalibrationInProgress,
}
