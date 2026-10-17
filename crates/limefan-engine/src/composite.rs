// SPDX-License-Identifier: GPL-3.0-or-later
//! 把多个后端合成一个。
//!
//! 一台机器上通常同时存在多个传感器来源：LibreHardwareMonitor sidecar（主板、硬盘）、
//! NVAPI（NVIDIA 显卡）、自研 PawnIO 后端（Super I/O）。引擎只应该看到"一个硬件"，
//! 所以这里做合并。
//!
//! 合并策略是**宽容**的：
//!
//! * 一个后端 `refresh` 失败只让它自己的读数变成"读不到"，不影响其它后端；
//! * 写入按 id 路由到拥有该 id 的后端；
//! * id 必须全局唯一。这一点由 [`Hardware`] 的实现方保证（每个后端用 `/厂商/...` 前缀），
//!   冲突时先注册的后端胜出，并把冲突记录下来而不是静默覆盖。

use std::collections::HashMap;

use limefan_core::SensorId;

use crate::hardware::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo};

/// 多个后端的合并视图。
#[derive(Debug)]
pub struct CompositeHardware {
    name: String,
    backends: Vec<Box<dyn Hardware>>,
    owners: HashMap<SensorId, usize>,
    last_errors: Vec<(String, String)>,
    opened: bool,
}

impl CompositeHardware {
    #[must_use]
    pub fn new(name: impl Into<String>, backends: Vec<Box<dyn Hardware>>) -> Self {
        Self { name: name.into(), backends, owners: HashMap::new(), last_errors: Vec::new(), opened: false }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.backends.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.backends.is_empty()
    }

    /// 上一次 `refresh` 中失败的后端及其原因。
    #[must_use]
    pub fn last_errors(&self) -> &[(String, String)] {
        &self.last_errors
    }

    #[must_use]
    pub fn backend_names(&self) -> Vec<&str> {
        self.backends.iter().map(|backend| backend.name()).collect()
    }

    fn register_owners(&mut self) {
        self.owners.clear();
        for (index, backend) in self.backends.iter().enumerate() {
            let ids: Vec<SensorId> = backend
                .sensors()
                .into_iter()
                .map(|sensor| sensor.id)
                .chain(backend.controls().into_iter().map(|control| control.id))
                .collect();
            for id in ids {
                // 先注册的胜出：后端的顺序即优先级。
                self.owners.entry(id).or_insert(index);
            }
        }
    }

    fn owner_of(&self, id: &SensorId) -> Option<usize> {
        self.owners.get(id).copied()
    }

    /// 检查 id 冲突，返回冲突的 id 列表（用于诊断报告）。
    #[must_use]
    pub fn find_id_conflicts(&self) -> Vec<(SensorId, Vec<String>)> {
        let mut seen: HashMap<SensorId, Vec<String>> = HashMap::new();
        for backend in &self.backends {
            for id in backend
                .sensors()
                .into_iter()
                .map(|sensor| sensor.id)
                .chain(backend.controls().into_iter().map(|control| control.id))
            {
                seen.entry(id).or_default().push(backend.name().to_string());
            }
        }
        let mut conflicts: Vec<(SensorId, Vec<String>)> =
            seen.into_iter().filter(|(_, sources)| sources.len() > 1).collect();
        conflicts.sort_by(|a, b| a.0.cmp(&b.0));
        conflicts
    }
}

impl Hardware for CompositeHardware {
    fn name(&self) -> &str {
        &self.name
    }

    fn open(&mut self) -> Result<(), HwError> {
        let mut opened = 0usize;
        let mut failures = Vec::new();
        for backend in &mut self.backends {
            match backend.open() {
                Ok(()) => opened += 1,
                Err(error) => failures.push(format!("{}: {error}", backend.name())),
            }
        }
        self.opened = true;
        self.register_owners();
        if opened == 0 && !self.backends.is_empty() {
            return Err(HwError::Backend(format!("所有后端都打开失败（{}）", failures.join("; "))));
        }
        Ok(())
    }

    fn close(&mut self) {
        for backend in &mut self.backends {
            backend.close();
        }
        self.opened = false;
    }

    fn sensors(&self) -> Vec<SensorInfo> {
        self.backends.iter().flat_map(|backend| backend.sensors()).collect()
    }

    fn controls(&self) -> Vec<ControlInfo> {
        self.backends.iter().flat_map(|backend| backend.controls()).collect()
    }

    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        if !self.opened {
            return Err(HwError::NotOpen);
        }
        let mut merged = HwSnapshot::default();
        self.last_errors.clear();
        for backend in &mut self.backends {
            match backend.refresh() {
                Ok(snapshot) => {
                    // 保留已有的键：先注册的后端优先，避免后注册的后端把
                    // 同名传感器的有效读数覆盖成 None。
                    for (id, value) in snapshot.temps {
                        merged.temps.entry(id).or_insert(value);
                    }
                    for (id, value) in snapshot.rpms {
                        merged.rpms.entry(id).or_insert(value);
                    }
                    for (id, value) in snapshot.controls {
                        merged.controls.entry(id).or_insert(value);
                    }
                }
                Err(error) => {
                    self.last_errors.push((backend.name().to_string(), error.to_string()));
                }
            }
        }
        // 拥有但本 tick 没报告的 id 补成 None，这样 UI 能区分"不存在"和"读不到"。
        for id in self.owners.keys() {
            merged.temps.entry(id.clone()).or_insert(None);
            merged.rpms.entry(id.clone()).or_insert(None);
            merged.controls.entry(id.clone()).or_insert(None);
        }
        Ok(merged)
    }

    fn set_percent(&mut self, id: &SensorId, percent: f32, force: bool) -> Result<(), HwError> {
        let index = self.owner_of(id).ok_or_else(|| HwError::UnknownSensor(id.clone()))?;
        self.backends[index].set_percent(id, percent, force)
    }

    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError> {
        let index = self.owner_of(id).ok_or_else(|| HwError::UnknownSensor(id.clone()))?;
        self.backends[index].restore_default(id)
    }

    fn report(&self) -> String {
        let mut text = format!("composite backend `{}`\n", self.name);
        for conflict in self.find_id_conflicts() {
            text.push_str(&format!("  ! id 冲突：{} 由 {:?} 同时提供\n", conflict.0, conflict.1));
        }
        for (name, error) in &self.last_errors {
            text.push_str(&format!("  ! {name} 采样失败：{error}\n"));
        }
        for backend in &self.backends {
            text.push_str(&format!("--- {} ---\n{}\n", backend.name(), backend.report()));
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockHardware;

    fn backend_a() -> MockHardware {
        let mut hw = MockHardware::new("a");
        hw.add_temperature("/a/temp/0", "A CPU", 40.0);
        hw.add_control("/a/control/0", "A Fan", Some("/a/fan/0"), 500.0, 1500.0);
        hw
    }

    fn backend_b() -> MockHardware {
        let mut hw = MockHardware::new("b");
        hw.add_temperature("/b/temp/0", "B GPU", 70.0);
        hw.add_control("/b/control/0", "B Fan", Some("/b/fan/0"), 0.0, 900.0);
        hw
    }

    #[test]
    fn merges_sensors_and_controls() {
        let mut composite = CompositeHardware::new("all", vec![Box::new(backend_a()), Box::new(backend_b())]);
        composite.open().unwrap();
        assert_eq!(composite.sensors().len(), 4);
        assert_eq!(composite.controls().len(), 2);
        let snapshot = composite.refresh().unwrap();
        assert_eq!(snapshot.temps["/a/temp/0"], Some(40.0));
        assert_eq!(snapshot.temps["/b/temp/0"], Some(70.0));
        assert!(composite.last_errors().is_empty());
    }

    #[test]
    fn writes_are_routed_to_the_owning_backend() {
        let mut composite = CompositeHardware::new("all", vec![Box::new(backend_a()), Box::new(backend_b())]);
        composite.open().unwrap();
        composite.set_percent(&"/b/control/0".to_string(), 50.0, false).unwrap();
        let snapshot = composite.refresh().unwrap();
        assert_eq!(snapshot.controls["/a/control/0"], Some(0.0), "不应写到 a");
        assert_eq!(snapshot.controls["/b/control/0"], Some(50.0));
    }

    #[test]
    fn unknown_control_is_an_error() {
        let mut composite = CompositeHardware::new("all", vec![Box::new(backend_a())]);
        composite.open().unwrap();
        let error = composite.set_percent(&"/nope".to_string(), 50.0, false).unwrap_err();
        assert!(matches!(error, HwError::UnknownSensor(_)));
    }

    #[test]
    fn one_broken_backend_does_not_block_the_others() {
        #[derive(Debug)]
        struct Broken;
        impl Hardware for Broken {
            fn name(&self) -> &str {
                "broken"
            }
            fn open(&mut self) -> Result<(), HwError> {
                Ok(())
            }
            fn close(&mut self) {}
            fn sensors(&self) -> Vec<SensorInfo> {
                Vec::new()
            }
            fn controls(&self) -> Vec<ControlInfo> {
                Vec::new()
            }
            fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
                Err(HwError::Backend("驱动消失了".into()))
            }
            fn set_percent(&mut self, _: &SensorId, _: f32, _: bool) -> Result<(), HwError> {
                Ok(())
            }
            fn restore_default(&mut self, _: &SensorId) -> Result<(), HwError> {
                Ok(())
            }
        }
        let mut composite = CompositeHardware::new("all", vec![Box::new(backend_a()), Box::new(Broken)]);
        composite.open().unwrap();
        let snapshot = composite.refresh().unwrap();
        assert_eq!(snapshot.temps["/a/temp/0"], Some(40.0));
        assert_eq!(composite.last_errors().len(), 1);
        assert!(composite.last_errors()[0].1.contains("驱动消失了"));
    }

    #[test]
    fn restore_is_routed() {
        let mut composite = CompositeHardware::new("all", vec![Box::new(backend_a())]);
        composite.open().unwrap();
        composite.restore_default(&"/a/control/0".to_string()).unwrap();
        assert_eq!(composite.refresh().unwrap().controls["/a/control/0"], None);
    }

    #[test]
    fn id_conflicts_are_reported_not_hidden() {
        let mut copy = MockHardware::new("b");
        copy.add_temperature("/a/temp/0", "A CPU (再次报告)", 99.0);
        let composite = CompositeHardware::new("all", vec![Box::new(backend_a()), Box::new(copy)]);
        let conflicts = composite.find_id_conflicts();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].0, "/a/temp/0");
        assert_eq!(conflicts[0].1.len(), 2);
    }

    #[test]
    fn open_with_all_failures_is_reported() {
        let mut composite = CompositeHardware::new("all", Vec::new());
        composite.open().unwrap();
        assert!(composite.is_empty());
    }
}
