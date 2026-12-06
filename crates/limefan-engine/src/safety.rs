// SPDX-License-Identifier: GPL-3.0-or-later
//! 异常告警与应急满速状态机。

use std::collections::BTreeMap;

use limefan_config::SafetyConfig;
use limefan_core::SensorId;
use serde::{Deserialize, Serialize};

/// 告警类型。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AlertKind {
    /// 风扇或水泵在非零指令下连续读到 0 RPM（疑似卡死或掉线）。
    FanStall { control: SensorId },
    /// 传感器温度达到或超过告警阈值。
    OverTemp { sensor: SensorId },
    /// 已进入应急 100% 满速模式。
    EmergencyActive,
}

/// 一条引擎告警。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineAlert {
    pub kind: AlertKind,
    pub message: String,
}

/// 控制点告警检查输入。
pub(crate) struct ControlCheck {
    pub(crate) id: SensorId,
    pub(crate) name: String,
    pub(crate) enabled: bool,
    pub(crate) command: Option<f32>,
    pub(crate) rpm: Option<f32>,
    pub(crate) start_percent: f32,
    pub(crate) calibrating: bool,
}

/// 跟踪停转计数与自动应急迟滞。
#[derive(Debug, Default)]
pub(crate) struct SafetyTracker {
    stall_counters: BTreeMap<SensorId, u32>,
    manual_emergency: bool,
    auto_emergency: bool,
}

impl SafetyTracker {
    pub(crate) fn set_manual_emergency(&mut self, active: bool) {
        self.manual_emergency = active;
    }

    #[must_use]
    pub(crate) const fn is_emergency(&self) -> bool {
        self.manual_emergency || self.auto_emergency
    }

    /// 评估自动应急温度触发（含 5°C 迟滞退出）。
    pub(crate) fn update_auto_emergency(
        &mut self,
        safety: &SafetyConfig,
        temps: &BTreeMap<SensorId, Option<f32>>,
    ) {
        let Some(limit) = safety.emergency_temp_c else {
            self.auto_emergency = false;
            return;
        };
        let max_temp =
            temps.values().flatten().copied().filter(|t| t.is_finite()).fold(f32::NEG_INFINITY, f32::max);
        if max_temp >= limit {
            self.auto_emergency = true;
        } else if self.auto_emergency && max_temp <= limit - 5.0 {
            self.auto_emergency = false;
        }
    }

    /// 收集本 tick 的异常告警。
    pub(crate) fn collect_alerts(
        &mut self,
        safety: &SafetyConfig,
        temps: &BTreeMap<SensorId, Option<f32>>,
        controls: &[ControlCheck],
    ) -> Vec<EngineAlert> {
        let mut alerts = Vec::new();
        if self.is_emergency() {
            let reason =
                if self.manual_emergency { "手动应急全速" } else { "高温自动应急全速" };
            alerts.push(EngineAlert {
                kind: AlertKind::EmergencyActive,
                message: format!("应急模式已激活（{reason}）：全部已启用风扇强制 100%"),
            });
        }
        if let Some(alarm_c) = safety.temp_alarm_c {
            collect_temp_alerts(alarm_c, temps, &mut alerts);
        }
        if safety.stall_ticks > 0 {
            self.collect_stall_alerts(safety.stall_ticks, controls, &mut alerts);
        }
        alerts
    }

    fn collect_stall_alerts(
        &mut self,
        stall_ticks: u32,
        controls: &[ControlCheck],
        alerts: &mut Vec<EngineAlert>,
    ) {
        for c in controls {
            let expected_spinning =
                c.enabled && !c.calibrating && c.command.is_some_and(|cmd| cmd > c.start_percent.max(20.0));
            if expected_spinning && c.rpm == Some(0.0) {
                let count = self.stall_counters.entry(c.id.clone()).or_insert(0);
                *count += 1;
                if *count >= stall_ticks {
                    let label = if c.name.is_empty() { c.id.as_str() } else { c.name.as_str() };
                    alerts.push(EngineAlert {
                        kind: AlertKind::FanStall { control: c.id.clone() },
                        message: format!("风扇疑似停转：{label}（指令有输出但连续 {count} 秒 0 RPM）"),
                    });
                }
            } else {
                self.stall_counters.insert(c.id.clone(), 0);
            }
        }
    }
}

fn collect_temp_alerts(alarm_c: f32, temps: &BTreeMap<SensorId, Option<f32>>, alerts: &mut Vec<EngineAlert>) {
    for (id, value) in temps {
        if let Some(temp) = value
            && temp.is_finite()
            && *temp >= alarm_c
        {
            alerts.push(EngineAlert {
                kind: AlertKind::OverTemp { sensor: id.clone() },
                message: format!("温度过高：{id} 当前 {temp:.1} °C（阈值 {alarm_c:.1} °C）"),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_emergency_triggers_and_uses_hysteresis() {
        let mut tracker = SafetyTracker::default();
        let safety = SafetyConfig { emergency_temp_c: Some(90.0), ..Default::default() };
        let mut temps = BTreeMap::new();
        temps.insert("cpu".into(), Some(90.5));
        tracker.update_auto_emergency(&safety, &temps);
        assert!(tracker.is_emergency());

        // 降到 87°C（未低于 85°C 迟滞下限），保持应急模式
        temps.insert("cpu".into(), Some(87.0));
        tracker.update_auto_emergency(&safety, &temps);
        assert!(tracker.is_emergency());

        // 降到 84.5°C，退出应急模式
        temps.insert("cpu".into(), Some(84.5));
        tracker.update_auto_emergency(&safety, &temps);
        assert!(!tracker.is_emergency());
    }

    #[test]
    fn stall_alert_fires_after_consecutive_zero_rpms() {
        let mut tracker = SafetyTracker::default();
        let safety = SafetyConfig { stall_ticks: 3, ..Default::default() };
        let temps = BTreeMap::new();
        let controls = vec![ControlCheck {
            id: "/lpc/fan0".into(),
            name: "CPU Fan".into(),
            enabled: true,
            command: Some(50.0),
            rpm: Some(0.0),
            start_percent: 20.0,
            calibrating: false,
        }];

        assert!(tracker.collect_alerts(&safety, &temps, &controls).is_empty());
        assert!(tracker.collect_alerts(&safety, &temps, &controls).is_empty());
        let alerts = tracker.collect_alerts(&safety, &temps, &controls);
        assert_eq!(alerts.len(), 1);
        assert!(matches!(alerts[0].kind, AlertKind::FanStall { .. }));
    }
}
