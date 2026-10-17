// SPDX-License-Identifier: GPL-3.0-or-later
//! 用于测试、CI 与 `limefan sim` 的模拟后端。
//!
//! 它不只是个桩：它模拟了"占空比 → 转速"的物理响应，所以可以拿它跑完整的
//! 闭环回归测试，也可以在没有 Windows 机器的情况下演示控制行为。

use std::collections::BTreeMap;

use limefan_core::{SensorId, SensorKind};

use crate::hardware::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo};

/// 一次写入记录。
#[derive(Debug, Clone, PartialEq)]
pub enum MockAction {
    Set { id: SensorId, percent: f32, force: bool },
    Restore { id: SensorId },
}

/// 模拟后端。
#[derive(Debug, Clone)]
pub struct MockHardware {
    name: String,
    open: bool,
    temps: BTreeMap<SensorId, Option<f32>>,
    rpms: BTreeMap<SensorId, Option<f32>>,
    controls: BTreeMap<SensorId, Option<f32>>,
    paired: BTreeMap<SensorId, SensorId>,
    names: BTreeMap<SensorId, String>,
    /// 每个控制点的风扇响应：`(0% 时的转速, 100% 时的转速)`。
    fan_response: BTreeMap<SensorId, (f32, f32)>,
    /// 脚本化的温度变化，每 tick 消费一帧（可循环）。
    script: Vec<BTreeMap<SensorId, Option<f32>>>,
    script_cursor: usize,
    script_loops: bool,
    /// 模拟"别的程序在抢写"：每次 `refresh` 后把控制点改成这个值。
    forced_hardware_percent: Option<f32>,
    actions: Vec<MockAction>,
}

impl Default for MockHardware {
    fn default() -> Self {
        Self::new("mock")
    }
}

impl MockHardware {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            open: false,
            temps: BTreeMap::new(),
            rpms: BTreeMap::new(),
            controls: BTreeMap::new(),
            paired: BTreeMap::new(),
            names: BTreeMap::new(),
            fan_response: BTreeMap::new(),
            script: Vec::new(),
            script_cursor: 0,
            script_loops: false,
            forced_hardware_percent: None,
            actions: Vec::new(),
        }
    }

    /// 一台有两把风扇、一个 CPU 温度源的典型机器。
    #[must_use]
    pub fn typical() -> Self {
        let mut hw = Self::new("mock-nct6687");
        hw.add_temperature("/amdcpu/0/temperature/0", "CPU (Tctl/Tdie)", 45.0);
        hw.add_temperature("/lpc/nct6687d/temperature/0", "System", 35.0);
        hw.add_control("/lpc/nct6687d/control/0", "CPU Fan", Some("/lpc/nct6687d/fan/0"), 900.0, 2200.0);
        hw.add_control(
            "/lpc/nct6687d/control/1",
            "System Fan #1",
            Some("/lpc/nct6687d/fan/1"),
            600.0,
            1500.0,
        );
        hw
    }

    pub fn add_temperature(&mut self, id: &str, name: &str, value: f32) {
        self.temps.insert(id.into(), Some(value));
        self.names.insert(id.into(), name.into());
    }

    /// 添加一个控制点。`rpm_at_zero` / `rpm_at_full` 描述风扇的转速响应。
    pub fn add_control(
        &mut self,
        id: &str,
        name: &str,
        paired_rpm: Option<&str>,
        rpm_at_zero: f32,
        rpm_at_full: f32,
    ) {
        self.controls.insert(id.into(), Some(0.0));
        self.names.insert(id.into(), name.into());
        self.fan_response.insert(id.into(), (rpm_at_zero, rpm_at_full));
        if let Some(rpm_id) = paired_rpm {
            self.paired.insert(id.into(), rpm_id.into());
            self.names.insert(rpm_id.into(), format!("{name} RPM"));
            self.rpms.insert(rpm_id.into(), Some(rpm_at_zero));
        }
    }

    pub fn set_temperature(&mut self, id: &str, value: Option<f32>) {
        self.temps.insert(id.into(), value.filter(|v| v.is_finite()));
    }

    /// 装入一段脚本化的温度序列。
    pub fn set_script(&mut self, script: Vec<BTreeMap<SensorId, Option<f32>>>, loops: bool) {
        self.script = script;
        self.script_cursor = 0;
        self.script_loops = loops;
    }

    /// 让后端在每次 `refresh` 时把控制点值改成 `percent`（模拟外部程序抢写）。
    pub fn set_forced_hardware_percent(&mut self, percent: Option<f32>) {
        self.forced_hardware_percent = percent;
    }

    #[must_use]
    pub fn actions(&self) -> &[MockAction] {
        &self.actions
    }

    pub fn clear_actions(&mut self) {
        self.actions.clear();
    }

    #[must_use]
    pub fn last_action(&self) -> Option<&MockAction> {
        self.actions.last()
    }

    #[must_use]
    pub fn hardware_percent(&self, id: &str) -> Option<f32> {
        self.controls.get(id).copied().flatten()
    }

    fn apply_script(&mut self) {
        if self.script.is_empty() {
            return;
        }
        if self.script_cursor >= self.script.len() {
            if !self.script_loops {
                return;
            }
            self.script_cursor = 0;
        }
        let frame = self.script[self.script_cursor].clone();
        self.script_cursor += 1;
        for (id, value) in frame {
            self.temps.insert(id, value.filter(|v| v.is_finite()));
        }
    }

    fn update_rpm_from_duty(&mut self, id: &str) {
        let Some((low, high)) = self.fan_response.get(id).copied() else {
            return;
        };
        let Some(percent) = self.controls.get(id).copied().flatten() else {
            return;
        };
        let rpm = low + (high - low) * (percent / 100.0);
        let rpm_id = self.paired.get(id).cloned();
        if let Some(rpm_id) = rpm_id {
            self.rpms.insert(rpm_id, Some(rpm.round()));
        }
    }
}

impl Hardware for MockHardware {
    fn name(&self) -> &str {
        &self.name
    }

    fn open(&mut self) -> Result<(), HwError> {
        self.open = true;
        Ok(())
    }

    fn close(&mut self) {
        self.open = false;
    }

    fn sensors(&self) -> Vec<SensorInfo> {
        let origin = self.name.clone();
        self.temps
            .keys()
            .map(|id| SensorInfo {
                id: id.clone(),
                name: self.names.get(id).cloned().unwrap_or_else(|| id.clone()),
                origin: origin.clone(),
                kind: SensorKind::Temperature,
            })
            .chain(self.rpms.keys().map(|id| SensorInfo {
                id: id.clone(),
                name: self.names.get(id).cloned().unwrap_or_else(|| id.clone()),
                origin: origin.clone(),
                kind: SensorKind::Rpm,
            }))
            .collect()
    }

    fn controls(&self) -> Vec<ControlInfo> {
        self.controls
            .keys()
            .map(|id| ControlInfo {
                id: id.clone(),
                name: self.names.get(id).cloned().unwrap_or_else(|| id.clone()),
                origin: self.name.clone(),
                paired_rpm: self.paired.get(id).cloned(),
                supports_restore: true,
            })
            .collect()
    }

    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        if !self.open {
            return Err(HwError::NotOpen);
        }
        self.apply_script();
        if let Some(percent) = self.forced_hardware_percent {
            for value in self.controls.values_mut() {
                *value = Some(percent);
            }
            let ids: Vec<SensorId> = self.controls.keys().cloned().collect();
            for id in ids {
                self.update_rpm_from_duty(&id);
            }
        }
        Ok(HwSnapshot { temps: self.temps.clone(), rpms: self.rpms.clone(), controls: self.controls.clone() })
    }

    fn set_percent(&mut self, id: &SensorId, percent: f32, force: bool) -> Result<(), HwError> {
        if !self.controls.contains_key(id) {
            return Err(HwError::UnknownSensor(id.clone()));
        }
        let percent = percent.clamp(0.0, 100.0);
        self.controls.insert(id.clone(), Some(percent));
        self.actions.push(MockAction::Set { id: id.clone(), percent, force });
        self.update_rpm_from_duty(id);
        Ok(())
    }

    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError> {
        if !self.controls.contains_key(id) {
            return Err(HwError::UnknownSensor(id.clone()));
        }
        self.controls.insert(id.clone(), None);
        self.actions.push(MockAction::Restore { id: id.clone() });
        Ok(())
    }

    fn report(&self) -> String {
        format!(
            "mock backend `{}`: {} temperature sensors, {} controls",
            self.name,
            self.temps.len(),
            self.controls.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpm_follows_duty() {
        let mut hw = MockHardware::typical();
        hw.open().unwrap();
        let snap = hw.refresh().unwrap();
        assert_eq!(snap.rpms["/lpc/nct6687d/fan/0"], Some(900.0));
        hw.set_percent(&"/lpc/nct6687d/control/0".to_string(), 50.0, false).unwrap();
        let snap = hw.refresh().unwrap();
        assert_eq!(snap.rpms["/lpc/nct6687d/fan/0"], Some(1550.0));
    }

    #[test]
    fn script_is_consumed_then_holds() {
        let mut hw = MockHardware::typical();
        hw.open().unwrap();
        let mut a = BTreeMap::new();
        a.insert("/amdcpu/0/temperature/0".to_string(), Some(50.0));
        let mut b = BTreeMap::new();
        b.insert("/amdcpu/0/temperature/0".to_string(), Some(60.0));
        hw.set_script(vec![a, b], false);
        assert_eq!(hw.refresh().unwrap().temps["/amdcpu/0/temperature/0"], Some(50.0));
        assert_eq!(hw.refresh().unwrap().temps["/amdcpu/0/temperature/0"], Some(60.0));
        assert_eq!(hw.refresh().unwrap().temps["/amdcpu/0/temperature/0"], Some(60.0));
    }

    #[test]
    fn restore_marks_control_as_unknown() {
        let mut hw = MockHardware::typical();
        hw.open().unwrap();
        hw.restore_default(&"/lpc/nct6687d/control/0".to_string()).unwrap();
        assert_eq!(hw.refresh().unwrap().controls["/lpc/nct6687d/control/0"], None);
    }
}
