// SPDX-License-Identifier: GPL-3.0-or-later
//! 曲线基础类型：`CommandMode` 与 `MixFunction`。

use serde::{Deserialize, Serialize};

/// 曲线输出的单位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandMode {
    /// 0..=100 的占空比。
    #[default]
    Percent,
    /// 目标转速；由控制层用校准表换算成占空比。
    Rpm,
}

impl CommandMode {
    /// 该模式下的输出上限。
    #[must_use]
    pub const fn ceiling(self) -> f32 {
        match self {
            Self::Percent => 100.0,
            Self::Rpm => crate::calibration::MAX_RPM,
        }
    }
}

/// 混合函数（曲线之间、传感器之间共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MixFunction {
    /// 取最大值——"跟着最热的部件走"，最常用的安全选择。
    #[default]
    Max,
    Min,
    Average,
    Sum,
    /// 第一条减去其余各条。
    Subtract,
}

impl MixFunction {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Max => "max",
            Self::Min => "min",
            Self::Average => "average",
            Self::Sum => "sum",
            Self::Subtract => "subtract",
        }
    }
}
