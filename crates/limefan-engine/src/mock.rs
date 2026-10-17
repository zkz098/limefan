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
    /// 每个控制点的风扇响应曲线：按占空比升序的 `(percent, rpm)` 点，分段线性。
    ///
    /// 用分段线性而不是"两点直线"是有必要的：真实风扇的 %↔RPM 关系明显非线性，
    /// 而校准校验（`CalibrationCheck`）正是拿"实测 RPM"和"校准表反推 RPM"比较，
    /// 所以模拟器的响应必须能贴合校准表，否则会凭空报出"被外部覆盖"。
    fan_map: BTreeMap<SensorId, Vec<(f32, f32)>>,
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
            fan_map: BTreeMap::new(),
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
        self.fan_map.insert(id.into(), vec![(0.0, rpm_at_zero), (100.0, rpm_at_full)]);
        if let Some(rpm_id) = paired_rpm {
            self.paired.insert(id.into(), rpm_id.into());
            self.names.insert(rpm_id.into(), format!("{name} RPM"));
            self.rpms.insert(rpm_id.into(), Some(rpm_at_zero));
        }
    }

    /// 直接指定某个控制点的风扇响应曲线。
    pub fn set_fan_map(&mut self, id: &str, mut points: Vec<(f32, f32)>) {
        points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        self.fan_map.insert(id.into(), points);
    }

    /// 按一份配置构造模拟硬件：配置引用了什么，模拟器就提供什么。
    ///
    /// 这让 `limefan sim` 变成"配置回归工具"——不需要真机就能验证一份配置是否
    /// 能正常收敛、有没有写错的传感器名。风扇响应直接采用配置里的校准表，
    /// 所以 RPM 模式与校准校验都会像在真机上一样工作。
    #[must_use]
    pub fn for_config(config: &crate::LimefanConfig) -> Self {
        let mut hw = Self::new("mock");
        // 温度源：曲线与自定义传感器引用到的 id，以及自定义传感器的名字本身。
        for curve in &config.curves {
            if let Some(source) = curve.config.temperature_source() {
                hw.ensure_temperature(source, 45.0);
            }
        }
        for sensor in &config.custom_sensors {
            for source in sensor.config.sources() {
                hw.ensure_temperature(source, 45.0);
            }
            hw.ensure_temperature(&sensor.name, 45.0);
        }
        // 控制点：有校准表就用校准表（于是 RPM 模式与校准校验都像真机），
        // 否则用一把"低于 15% 不转"的典型风扇 —— 这样 `--backend fake calibrate`
        // 能真正走完"逐步降速 → 停转 → 找启动点"那条路径。
        for control in &config.controls {
            hw.ensure_control(&control.id, control.paired_rpm.as_deref());
            // 用配置里的名字，`sim` 的表格里才认得出来
            if !control.name.is_empty() {
                hw.set_name(&control.id, &control.name);
            }
            if control.calibration.len() >= 2 {
                hw.set_fan_map(
                    &control.id,
                    control
                        .calibration
                        .iter()
                        .map(|point| (f32::from(point.percent), f32::from(point.rpm)))
                        .collect(),
                );
            } else {
                hw.set_fan_map(&control.id, vec![(0.0, 0.0), (14.0, 0.0), (15.0, 180.0), (100.0, 1800.0)]);
            }
        }
        // sync 曲线引用的控制点可能没有单独的配置条目
        for curve in &config.curves {
            if let limefan_core::CurveConfig::Sync(sync) = &curve.config
                && !sync.control.is_empty()
            {
                hw.ensure_control(&sync.control, None);
            }
        }
        hw
    }

    /// 没有该温度源时补一个（已有则保留原值）。
    pub fn ensure_temperature(&mut self, id: &str, value: f32) {
        if !self.temps.contains_key(id) {
            self.add_temperature(id, id, value);
        }
    }

    /// 改一个传感器的显示名（`sim` 的表格里用得到）。
    pub fn set_name(&mut self, id: &str, name: &str) {
        self.names.insert(id.into(), name.into());
    }

    /// 没有该控制点时补一个（已有则保留）。
    pub fn ensure_control(&mut self, id: &str, paired_rpm: Option<&str>) {
        if !self.controls.contains_key(id) {
            self.add_control(id, id, paired_rpm, 600.0, 1800.0);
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
        let Some(map) = self.fan_map.get(id) else {
            return;
        };
        let Some(percent) = self.controls.get(id).copied().flatten() else {
            // 控制权已交还固件：固件曲线我们不知道，保守地报告"读不到"。
            if let Some(rpm_id) = self.paired.get(id).cloned() {
                self.rpms.insert(rpm_id, None);
            }
            return;
        };
        let rpm = interpolate_rpm(map, percent);
        if let Some(rpm_id) = self.paired.get(id).cloned() {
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

/// 在 `(percent, rpm)` 点集上做分段线性插值。
fn interpolate_rpm(map: &[(f32, f32)], percent: f32) -> f32 {
    let Some(first) = map.first() else {
        return 0.0;
    };
    if percent <= first.0 {
        return first.1;
    }
    for window in map.windows(2) {
        let (a, b) = (window[0], window[1]);
        if percent <= b.0 {
            let span = b.0 - a.0;
            if span.abs() < f32::EPSILON {
                return b.1;
            }
            return a.1 + (b.1 - a.1) * (percent - a.0) / span;
        }
    }
    map.last().map_or(0.0, |point| point.1)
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
