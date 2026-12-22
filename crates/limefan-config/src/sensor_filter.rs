// SPDX-License-Identifier: GPL-3.0-or-later
//! 无效 / 伪传感器自动识别规则（纯函数，跨平台可单测）。
//!
//! 真实主板上常见三类容易误导用户的传感器：
//! 1. **DDR5 SPD 上限/分辨率寄存器**：LHM 会把 `Thermal Sensor Low/High/Critical Limit`、
//!    `Resolution` 等配置寄存器暴露成 `/memory/dimm/*/temperature/{1..5}`，它们不是实时温度；
//! 2. **主板未接热敏电阻的浮空通道**：Super I/O 空针脚常年报 0–10 °C 或 125+ °C 或缺值；
//! 3. **未接风扇的空转通道**：转速传感器持续读到 0 RPM 或无读数。

use limefan_core::SensorKind;

/// 传感器被判为“疑似无效/伪传感器”的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuspectReason {
    /// 内存 SPD 上限/分辨率/迟滞寄存器（非实时温度）。
    SpdLimitRegister,
    /// 主板浮空/越界温度读数（如 ≤ 10 °C 或 ≥ 125 °C）。
    FloatingTemperature,
    /// 读数缺失或非有限数值。
    MissingReading,
    /// 未接风扇（0 RPM）。
    ZeroRpmFan,
}

impl SuspectReason {
    /// 面向 UI / CLI 的简短中文说明。
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SpdLimitRegister => "SPD 寄存器（非实时温度）",
            Self::FloatingTemperature => "疑似浮空/异常温度",
            Self::MissingReading => "读数缺失",
            Self::ZeroRpmFan => "0 RPM（疑似未接风扇）",
        }
    }
}

/// 判定某个传感器是否为疑似无效/伪传感器。
#[must_use]
pub fn classify_sensor_suspect(
    id: &str,
    name: &str,
    kind: SensorKind,
    value: Option<f32>,
) -> Option<SuspectReason> {
    if is_spd_pseudo_temp(id, name) {
        return Some(SuspectReason::SpdLimitRegister);
    }

    match kind {
        SensorKind::Temperature => match value {
            None => Some(SuspectReason::MissingReading),
            Some(v) if !v.is_finite() => Some(SuspectReason::MissingReading),
            Some(v) if is_floating_board_temp(id, v) => Some(SuspectReason::FloatingTemperature),
            Some(v) if !(-10.0..=125.0).contains(&v) => Some(SuspectReason::FloatingTemperature),
            _ => None,
        },
        SensorKind::Rpm => match value {
            None => Some(SuspectReason::MissingReading),
            Some(v) if !v.is_finite() => Some(SuspectReason::MissingReading),
            Some(v) if v <= 0.0 => Some(SuspectReason::ZeroRpmFan),
            _ => None,
        },
        SensorKind::Control | SensorKind::Other => None,
    }
}

/// 判断是否为 DDR5 SPD 上限/分辨率等非温度寄存器。
#[must_use]
pub fn is_spd_pseudo_temp(id: &str, name: &str) -> bool {
    let lower_name = name.to_ascii_lowercase();
    if lower_name.contains("low limit")
        || lower_name.contains("high limit")
        || lower_name.contains("critical limit")
        || lower_name.contains("thermal sensor resolution")
        || lower_name.contains("temperature resolution")
        || lower_name.contains("hysteresis")
    {
        return true;
    }

    let lower_id = id.to_ascii_lowercase();
    if let Some(rest) = lower_id.strip_prefix("/memory/dimm/")
        && let Some((_, suffix)) = rest.split_once("/temperature/")
        && let Ok(index) = suffix.parse::<u32>()
    {
        // DDR5 DIMM 真实温度在 temperature/0，1..5 通常是上限/分辨率寄存器。
        return index >= 1;
    }
    false
}

fn is_floating_board_temp(id: &str, value_c: f32) -> bool {
    let lower = id.to_ascii_lowercase();
    let is_board = lower.starts_with("/lpc/") || lower.starts_with("/hwmon/");
    is_board && (value_c <= 10.0 || value_c >= 125.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_ddr5_spd_limit_pseudo_sensors() {
        assert_eq!(
            classify_sensor_suspect(
                "/memory/dimm/1/temperature/1",
                "Thermal Sensor Low Limit",
                SensorKind::Temperature,
                Some(0.2),
            ),
            Some(SuspectReason::SpdLimitRegister)
        );
        assert_eq!(
            classify_sensor_suspect(
                "/memory/dimm/1/temperature/0",
                "DIMM #1 Temperature",
                SensorKind::Temperature,
                Some(40.8),
            ),
            None
        );
    }

    #[test]
    fn detects_floating_motherboard_temps_and_zero_rpm_fans() {
        assert_eq!(
            classify_sensor_suspect(
                "/lpc/nct6701d/0/temperature/3",
                "Temperature #3",
                SensorKind::Temperature,
                Some(3.0),
            ),
            Some(SuspectReason::FloatingTemperature)
        );
        assert_eq!(
            classify_sensor_suspect(
                "/lpc/nct6701d/0/temperature/1",
                "Temperature #1",
                SensorKind::Temperature,
                Some(40.5),
            ),
            None
        );
        assert_eq!(
            classify_sensor_suspect("/lpc/nct6701d/0/fan/4", "Fan #5", SensorKind::Rpm, Some(0.0)),
            Some(SuspectReason::ZeroRpmFan)
        );
        assert_eq!(
            classify_sensor_suspect("/lpc/nct6701d/0/fan/0", "Fan #1", SensorKind::Rpm, Some(1013.0)),
            None
        );
    }
}
