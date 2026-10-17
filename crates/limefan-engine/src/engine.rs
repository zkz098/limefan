// SPDX-License-Identifier: GPL-3.0-or-later
//! 1 Hz 控制环。
//!
//! 一个 tick 做的事情，顺序固定：
//!
//! ```text
//! refresh 硬件  →  自定义传感器  →  曲线（拓扑序）  →  控制点（算 + 写）  →  快照
//! ```
//!
//! 与常见的对标实现相比，这里把**自定义传感器放在曲线之前**：派生温度在
//! 同一个 tick 内就能影响曲线，而不是滞后一拍。这是有意的行为改进，
//! 1 Hz 下对用户没有可感知的差别，但让"时间平均 + 曲线"这类组合的响应
//! 更符合直觉。

use std::collections::BTreeMap;

use limefan_core::{
    CommandMode, ControlConfig, ControlInput, ControlRuntime, CurveInput, CurveSample, CustomSensor,
    FanCurve, SensorId, Step, is_valid_reading,
};

use crate::config::{HardwareInventory, LimefanConfig, topological_order};
use crate::hardware::{ControlInfo, Hardware, HwError, SensorInfo};

/// 后端连续失败多少次就放弃它（并把控制权交还固件）。
pub const MAX_REFRESH_FAILURES: u32 = 5;

/// 控制环周期。
pub const TICK: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("hardware error: {0}")]
    Hardware(#[from] HwError),
    #[error("config error: {0}")]
    Config(#[from] crate::config::ConfigError),
}

/// 一个控制点在某一 tick 的状态。
#[derive(Debug, Clone, PartialEq)]
pub struct ControlSnapshot {
    pub id: SensorId,
    pub name: String,
    pub enabled: bool,
    pub manual: bool,
    /// 本 tick 实际写出的百分比。
    pub command: Option<f32>,
    /// 硬件报告的百分比。
    pub hardware_percent: Option<f32>,
    /// 配对转速。
    pub rpm: Option<f32>,
    pub paired_rpm: Option<SensorId>,
    pub curve: Option<String>,
    /// 检测到别的程序在写这个控制点。
    pub external_override: bool,
    pub in_avoid: bool,
    pub activated: bool,
    pub calibration_valid: bool,
}

/// 一个 tick 结束后的完整状态，供 UI / CLI / IPC 消费。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// 自启动以来的 tick 序号。
    pub seq: u64,
    pub temps: BTreeMap<SensorId, Option<f32>>,
    pub rpms: BTreeMap<SensorId, Option<f32>>,
    pub curves: BTreeMap<String, Option<f32>>,
    pub controls: Vec<ControlSnapshot>,
    /// 本 tick 遇到的问题（人类可读）。
    pub errors: Vec<String>,
}

/// 引擎：拥有硬件句柄、曲线、控制点与自定义传感器。
pub struct Engine {
    hardware: Box<dyn Hardware>,
    config: LimefanConfig,
    curves: Vec<FanCurve>,
    curve_modes: BTreeMap<String, CommandMode>,
    curve_order: Vec<usize>,
    controls: Vec<ControlRuntime>,
    custom_sensors: Vec<CustomSensor>,
    custom_order: Vec<usize>,
    control_paired_rpm: BTreeMap<SensorId, SensorId>,
    inventory: HardwareInventory,
    sensor_info: Vec<SensorInfo>,
    control_info: Vec<ControlInfo>,
    snapshot: Snapshot,
    refresh_failures: u32,
    degraded: bool,
    shutdown: bool,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("hardware", &self.hardware.name())
            .field("curves", &self.curves.len())
            .field("controls", &self.controls.len())
            .field("custom_sensors", &self.custom_sensors.len())
            .field("seq", &self.snapshot.seq)
            .finish()
    }
}

impl Engine {
    /// 打开硬件、校验配置、构造引擎。
    pub fn new(mut hardware: Box<dyn Hardware>, config: LimefanConfig) -> Result<Self, EngineError> {
        hardware.open()?;

        let mut inventory = HardwareInventory::default();
        for sensor in hardware.sensors() {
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
        let control_info = hardware.controls();
        let mut control_paired_rpm = BTreeMap::new();
        for control in &control_info {
            inventory.add_control(&control.id, control.paired_rpm.as_deref());
            if let Some(rpm) = &control.paired_rpm {
                control_paired_rpm.insert(control.id.clone(), rpm.clone());
            }
        }

        let issues = config.validate(&inventory);

        // --- 曲线 ---
        let mut curves = Vec::with_capacity(config.curves.len());
        let mut curve_modes = BTreeMap::new();
        for entry in &config.curves {
            if curve_modes.contains_key(&entry.name) {
                continue; // 重名：只保留第一个，问题已在 validate 里报告
            }
            curve_modes.insert(entry.name.clone(), entry.mode);
            curves.push(FanCurve::new(entry.name.clone(), entry.mode, entry.config.clone()));
        }
        let curve_names: Vec<String> = curves.iter().map(|c| c.name().to_string()).collect();
        let curve_index = crate::config::index_by_name(&curve_names);
        let curve_deps: Vec<Vec<usize>> = curves
            .iter()
            .map(|curve| {
                curve
                    .config()
                    .referenced_curves()
                    .iter()
                    .filter_map(|name| curve_index.get(name).copied())
                    .collect()
            })
            .collect();
        let (curve_order, _cyclic) = topological_order(&curve_names, &curve_deps);

        // --- 自定义传感器 ---
        let mut custom_sensors = Vec::with_capacity(config.custom_sensors.len());
        for entry in &config.custom_sensors {
            custom_sensors.push(CustomSensor::new(entry.name.clone(), entry.config.clone()));
        }
        let custom_names: Vec<String> = custom_sensors.iter().map(|s| s.name().to_string()).collect();
        let custom_index = crate::config::index_by_name(&custom_names);
        let custom_deps: Vec<Vec<usize>> = custom_sensors
            .iter()
            .map(|sensor| {
                sensor
                    .config()
                    .sources()
                    .iter()
                    .filter_map(|source| custom_index.get(source.as_str()).copied())
                    .collect()
            })
            .collect();
        let (custom_order, _cyclic) = topological_order(&custom_names, &custom_deps);

        // --- 控制点 ---
        let mut controls: Vec<ControlRuntime> =
            config.controls.iter().map(|cfg| ControlRuntime::new(cfg.clone())).collect();
        // 硬件存在但配置里没有的控制点：补一个禁用条目，让用户能在 UI 里看到。
        for info in &control_info {
            if !config.controls.iter().any(|c| c.id == info.id) {
                controls.push(ControlRuntime::new(ControlConfig {
                    id: info.id.clone(),
                    name: info.name.clone(),
                    paired_rpm: info.paired_rpm.clone(),
                    enabled: false,
                    ..Default::default()
                }));
            }
        }

        let mut engine = Self {
            hardware,
            config,
            curves,
            curve_modes,
            curve_order,
            controls,
            custom_sensors,
            custom_order,
            control_paired_rpm,
            inventory,
            sensor_info: Vec::new(),
            control_info,
            snapshot: Snapshot::default(),
            refresh_failures: 0,
            degraded: false,
            shutdown: false,
        };
        engine.sensor_info = engine.hardware.sensors();
        engine.snapshot.seq = 0;
        engine.snapshot.errors = issues.iter().map(ToString::to_string).collect();
        Ok(engine)
    }

    /// 启动时收集到的配置问题（供 CLI / UI 展示）。
    #[must_use]
    pub fn config_issues(&self) -> &[String] {
        &self.snapshot.errors
    }

    #[must_use]
    pub fn inventory(&self) -> &HardwareInventory {
        &self.inventory
    }

    #[must_use]
    pub fn sensors(&self) -> &[SensorInfo] {
        &self.sensor_info
    }

    #[must_use]
    pub fn controls_info(&self) -> &[ControlInfo] {
        &self.control_info
    }

    #[must_use]
    pub fn hardware(&self) -> &dyn Hardware {
        self.hardware.as_ref()
    }

    #[must_use]
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// 后端是否已经因为连续失败而被降级。
    #[must_use]
    pub const fn is_degraded(&self) -> bool {
        self.degraded
    }

    /// 推进一个 tick。
    pub fn tick(&mut self) -> &Snapshot {
        if self.shutdown {
            return &self.snapshot;
        }
        let seq = self.snapshot.seq + 1;
        let mut errors = Vec::new();

        let hardware_snapshot = match self.hardware.refresh() {
            Ok(snapshot) => {
                self.refresh_failures = 0;
                snapshot
            }
            Err(error) => {
                self.refresh_failures += 1;
                errors.push(format!("硬件采样失败（第 {} 次）：{error}", self.refresh_failures));
                if self.refresh_failures >= MAX_REFRESH_FAILURES && !self.degraded {
                    self.degraded = true;
                    errors.push("后端连续失败，已交还全部控制权".to_string());
                    self.restore_all();
                }
                self.snapshot.seq = seq;
                self.snapshot.errors = errors;
                return &self.snapshot;
            }
        };

        // 1) 自定义传感器（先算，让本 tick 的曲线就能用上）
        let mut temps = hardware_snapshot.temps.clone();
        for &index in &self.custom_order {
            let sensor = &mut self.custom_sensors[index];
            let value = sensor.update(&temps);
            temps.insert(sensor.name().to_string(), value);
        }

        // 2) 曲线（拓扑序，保证 mix 能看到它引用的曲线本 tick 的值）
        let mut curve_values: BTreeMap<String, f32> = BTreeMap::new();
        for &index in &self.curve_order {
            let (name, mode) = (self.curves[index].name().to_string(), self.curves[index].mode());
            let input = CurveInput {
                temps: &temps,
                rpms: &hardware_snapshot.rpms,
                control_percent: &hardware_snapshot.controls,
                control_paired_rpm: &self.control_paired_rpm,
                curve_values: &curve_values,
            };
            if let Some(value) = self.curves[index].update(&input) {
                let _ = mode;
                curve_values.insert(name, value);
            }
        }

        // 3) 控制点：算 + 写
        let modes = self.curve_modes.clone();
        let mut control_snapshots = Vec::with_capacity(self.controls.len());
        for control in &mut self.controls {
            let (id, name, curve_name, paired_rpm, enabled, manual, calibration_valid) = {
                let cfg = control.config();
                (
                    cfg.id.clone(),
                    cfg.name.clone(),
                    cfg.curve.clone(),
                    cfg.paired_rpm.clone(),
                    cfg.enabled,
                    cfg.manual,
                    control.calibration().is_some(),
                )
            };
            let sample = curve_name.as_ref().and_then(|name| {
                curve_values.get(name).map(|value| CurveSample {
                    value: *value,
                    mode: modes.get(name).copied().unwrap_or_default(),
                })
            });
            let hardware_percent = hardware_snapshot.controls.get(&id).copied().flatten();
            let rpm =
                paired_rpm.as_ref().and_then(|rpm_id| hardware_snapshot.rpms.get(rpm_id)).copied().flatten();

            let step = control.step(ControlInput { curve: sample, hardware_percent, paired_rpm: rpm });
            match step {
                Step::Idle => {}
                Step::RestoreDefault => {
                    if let Err(error) = self.hardware.restore_default(&id) {
                        errors.push(format!("{id}: 交还固件失败：{error}"));
                    }
                }
                Step::Set { percent, force } => {
                    if let Err(error) = self.hardware.set_percent(&id, percent, force) {
                        errors.push(format!("{id}: 写入 {percent:.1}% 失败：{error}"));
                    }
                }
            }

            control_snapshots.push(ControlSnapshot {
                id,
                name,
                enabled,
                manual,
                command: control.last_command(),
                hardware_percent,
                rpm,
                paired_rpm,
                curve: curve_name,
                external_override: control.external_override(),
                in_avoid: control.in_avoid(),
                activated: control.is_activated(),
                calibration_valid,
            });
        }

        // 4) 发布快照
        let curves_snapshot =
            self.curves.iter().map(|curve| (curve.name().to_string(), curve.last())).collect();

        self.snapshot = Snapshot {
            seq,
            temps,
            rpms: hardware_snapshot.rpms,
            curves: curves_snapshot,
            controls: control_snapshots,
            errors,
        };
        &self.snapshot
    }

    /// 打开手动控制。
    pub fn set_manual(&mut self, control_id: &str, percent: f32) -> bool {
        self.mutate_control(control_id, |cfg| {
            cfg.manual = true;
            cfg.manual_percent = percent.clamp(0.0, 100.0);
            cfg.enabled = true;
        })
    }

    /// 开关一个控制点。
    pub fn set_enabled(&mut self, control_id: &str, enabled: bool) -> bool {
        self.mutate_control(control_id, |cfg| cfg.enabled = enabled)
    }

    /// 给控制点绑定曲线（`None` = 解绑）。
    pub fn assign_curve(&mut self, control_id: &str, curve: Option<String>) -> bool {
        self.mutate_control(control_id, |cfg| {
            cfg.manual = false;
            cfg.curve = curve.clone();
        })
    }

    /// 换整套配置。曲线与控制点的运行状态会被重建（风扇不会被瞬间重构到新值，
    /// 因为控制层的步进限幅仍然生效）。
    pub fn apply_config(&mut self, config: LimefanConfig) -> Result<Vec<String>, EngineError> {
        let issues = config.validate(&self.inventory);
        self.curves.clear();
        self.curve_modes.clear();
        for entry in &config.curves {
            if self.curve_modes.contains_key(&entry.name) {
                continue;
            }
            self.curve_modes.insert(entry.name.clone(), entry.mode);
            self.curves.push(FanCurve::new(entry.name.clone(), entry.mode, entry.config.clone()));
        }
        let names: Vec<String> = self.curves.iter().map(|c| c.name().to_string()).collect();
        let index = crate::config::index_by_name(&names);
        let deps: Vec<Vec<usize>> = self
            .curves
            .iter()
            .map(|curve| {
                curve.config().referenced_curves().iter().filter_map(|n| index.get(n).copied()).collect()
            })
            .collect();
        self.curve_order = topological_order(&names, &deps).0;

        self.custom_sensors.clear();
        for entry in &config.custom_sensors {
            self.custom_sensors.push(CustomSensor::new(entry.name.clone(), entry.config.clone()));
        }
        let names: Vec<String> = self.custom_sensors.iter().map(|s| s.name().to_string()).collect();
        let index = crate::config::index_by_name(&names);
        let deps: Vec<Vec<usize>> = self
            .custom_sensors
            .iter()
            .map(|sensor| {
                sensor.config().sources().iter().filter_map(|s| index.get(s.as_str()).copied()).collect()
            })
            .collect();
        self.custom_order = topological_order(&names, &deps).0;

        for control in &mut self.controls {
            let id = control.config().id.clone();
            match config.controls.iter().find(|c| c.id == id) {
                Some(cfg) => control.apply_config(cfg.clone()),
                None => {
                    let mut cfg = control.config().clone();
                    cfg.enabled = false;
                    cfg.curve = None;
                    cfg.manual = false;
                    control.apply_config(cfg);
                }
            }
        }
        self.config = config;
        Ok(issues.iter().map(ToString::to_string).collect())
    }

    /// 导出当前配置（含运行期间的 API 改动）。
    #[must_use]
    pub fn config(&self) -> LimefanConfig {
        let mut config = self.config.clone();
        config.controls = self.controls.iter().map(|c| c.config().clone()).collect();
        // 只保留硬件上真实存在的控制点，避免把"补出来的空条目"写回配置。
        config.controls.retain(|c| self.inventory.controls.contains(&c.id));
        config
    }

    /// 交还全部控制权（退出、崩溃恢复、后端降级时调用）。
    pub fn restore_all(&mut self) {
        let ids: Vec<SensorId> = self.controls.iter().map(|c| c.config().id.clone()).collect();
        for control in &mut self.controls {
            control.deactivate();
        }
        for id in ids {
            let _ = self.hardware.restore_default(&id);
        }
    }

    /// 关闭引擎：交还控制权并关闭硬件。
    pub fn shutdown(&mut self) {
        if self.shutdown {
            return;
        }
        self.restore_all();
        self.hardware.close();
        self.shutdown = true;
    }

    fn mutate_control(&mut self, control_id: &str, mutate: impl FnOnce(&mut ControlConfig)) -> bool {
        let Some(control) = self.controls.iter_mut().find(|c| c.config().id == control_id) else {
            return false;
        };
        let mut cfg = control.config().clone();
        mutate(&mut cfg);
        control.apply_config(cfg);
        true
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // 进程异常退出时也要把控制权交还 BIOS，否则风扇会锁在我们最后写入的值上。
        self.shutdown();
    }
}

/// 判断一个转速读数是否可用（0 是合法读数，表示风扇停转）。
#[must_use]
pub fn rpm_is_readable(value: f32) -> bool {
    is_valid_reading(value)
}
