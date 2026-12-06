// SPDX-License-Identifier: GPL-3.0-or-later
//! 1 Hz 控制环。
//!
//! 一个 tick 做的事情，顺序固定：
//!
//! ```text
//! refresh 硬件 → 自定义传感器 → 曲线（拓扑序）→ 控制点（算 + 写）→ 校准任务 → 快照
//! ```
//!
//! 与常见的对标实现相比，这里把**自定义传感器放在曲线之前**：派生温度在
//! 同一个 tick 内就能影响曲线，而不是滞后一拍。这是有意的行为改进，
//! 1 Hz 下对用户没有可感知的差别，但让"时间平均 + 曲线"这类组合的响应
//! 更符合直觉。

use std::collections::BTreeMap;

use limefan_core::{
    CalibrationProgress, CommandMode, ControlConfig, ControlInput, ControlRuntime, CurveInput, CurveSample,
    CustomSensor, FanCurve, ScannerOptions, SensorId, Step, is_valid_reading,
};

use limefan_config::{HardwareInventory, LimefanConfig, index_by_name, topological_order};

use crate::calibration_job::{CalibrationResult, CalibrationState};
pub use crate::error::EngineError;
use crate::hardware::{ControlInfo, Hardware, SensorInfo};
use crate::safety::{ControlCheck, EngineAlert, SafetyTracker};

/// 后端连续失败多少次就放弃它（并把控制权交还固件）。
pub const MAX_REFRESH_FAILURES: u32 = 5;

/// 控制环周期。
pub const TICK: std::time::Duration = std::time::Duration::from_secs(1);

/// 一个控制点在某一 tick 的状态。
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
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
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// 自启动以来的 tick 序号。
    pub seq: u64,
    pub temps: BTreeMap<SensorId, Option<f32>>,
    pub rpms: BTreeMap<SensorId, Option<f32>>,
    pub curves: BTreeMap<String, Option<f32>>,
    pub controls: Vec<ControlSnapshot>,
    /// 正在进行的校准任务（如果有）。
    pub calibration: Option<CalibrationProgress>,
    /// 本 tick 遇到的问题（人类可读）。
    pub errors: Vec<String>,
    /// 是否处于应急 100% 满速模式。
    #[serde(default)]
    pub emergency_mode: bool,
    /// 当前活跃的异常告警。
    #[serde(default)]
    pub alerts: Vec<EngineAlert>,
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
    calibration: CalibrationState,
    safety: SafetyTracker,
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

        let inventory = crate::hardware::inventory_of(hardware.as_ref());
        let control_info = hardware.controls();
        let mut control_paired_rpm = BTreeMap::new();
        for control in &control_info {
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
        let curve_index = index_by_name(&curve_names);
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
        let custom_index = index_by_name(&custom_names);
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
            calibration: CalibrationState::default(),
            safety: SafetyTracker::default(),
            refresh_failures: 0,
            degraded: false,
            shutdown: false,
        };
        engine.sensor_info = engine.hardware.sensors();
        engine.snapshot.seq = 0;
        engine.snapshot.errors = issues.iter().map(ToString::to_string).collect();
        Ok(engine)
    }

    /// 重新枚举硬件：重建传感器/控制点清单与配对关系。
    ///
    /// 休眠恢复之后必须做一次 —— 睡眠期间驱动可能被卸载重载、GPU 可能被重新初始化，
    /// 于是原来那批传感器 id 会失效。重建之后按 id 引用它们的曲线/控制点就又能用。
    ///
    /// **不动配置**：用户写的曲线与控制点原样保留，只是重新对照硬件。
    /// 硬件上已经不存在的控制点会被复位成"未激活"，免得 tick 里对着一个不存在的
    /// id 反复报错。返回这一趟发现的问题。
    pub fn reenumerate(&mut self) -> Vec<String> {
        self.inventory = crate::hardware::inventory_of(self.hardware.as_ref());
        self.control_info = self.hardware.controls();
        self.sensor_info = self.hardware.sensors();

        self.control_paired_rpm.clear();
        for control in &self.control_info {
            if let Some(rpm) = &control.paired_rpm {
                self.control_paired_rpm.insert(control.id.clone(), rpm.clone());
            }
        }
        // 硬件上新增的控制点：补一个禁用条目（与构造时一致）
        for info in &self.control_info {
            if !self.controls.iter().any(|control| control.config().id == info.id) {
                self.controls.push(ControlRuntime::new(ControlConfig {
                    id: info.id.clone(),
                    name: info.name.clone(),
                    paired_rpm: info.paired_rpm.clone(),
                    enabled: false,
                    ..Default::default()
                }));
            }
        }

        let known: Vec<SensorId> = self.control_info.iter().map(|info| info.id.clone()).collect();
        let mut dropped = Vec::new();
        for control in &mut self.controls {
            let id = control.config().id.clone();
            if !known.contains(&id) {
                control.deactivate();
                dropped.push(format!("控制点 {id} 在硬件上已经不存在了"));
            }
        }
        self.config.validate(&self.inventory).iter().map(ToString::to_string).chain(dropped).collect()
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

    /// 后端在启动时发现的、需要让用户知道的问题（例如 PawnIO 没装、主板传感器一个都没有）。
    ///
    /// 透传给控制面协议，让 UI/CLI 能显示出来 —— LHM 的失败是静默的，
    /// 这是把"为什么少了一堆传感器"送到用户眼前的唯一通道。
    #[must_use]
    pub fn hardware_warnings(&self) -> &[String] {
        self.hardware.warnings()
    }

    /// 后端名（用于状态页显示当前用的是哪个后端）。
    #[must_use]
    pub fn backend_name(&self) -> &str {
        self.hardware.name()
    }

    #[must_use]
    pub fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// 开关手动应急满速模式（开启后所有已启用风扇强制 100%）。
    pub fn set_emergency_mode(&mut self, active: bool) {
        self.safety.set_manual_emergency(active);
    }

    #[must_use]
    pub const fn emergency_mode(&self) -> bool {
        self.safety.is_emergency()
    }

    /// 后端是否已经因为连续失败而被降级。
    #[must_use]
    pub const fn is_degraded(&self) -> bool {
        self.degraded
    }

    /// 后端恢复之后清掉"已降级"状态，让控制点重新接管。
    ///
    /// `degraded` 原本只置位、从不清除，于是 sidecar 被重启、后端重新可用之后，
    /// 引擎会**永久**停在"已交还固件"的状态里 —— 表现就是"风扇再也不受控了，
    /// 重启服务才好"。监督者确认后端恢复时调这个。
    ///
    /// 控制点不需要在这里重新激活：它们是"未激活"状态，下一 tick 会从硬件当前
    /// 读数出发重新接管（与校准结束后一样）。
    pub fn clear_degraded(&mut self) -> bool {
        let was = self.degraded;
        self.degraded = false;
        self.refresh_failures = 0;
        was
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
                self.snapshot.calibration = self.calibration.status();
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
        let curve_values = self.evaluate_curves(&temps, &hardware_snapshot);

        // 2.5) 校准任务 & 应急满速判断
        self.safety.update_auto_emergency(&self.config.safety, &temps);
        let emergency = self.safety.is_emergency();
        //
        // 放在控制循环**之前**：这样本 tick 的快照里，"校准中的控制点指令"
        // 与"校准进度"出自同一次 step，两者不会差一拍（差一拍时调用方按
        // 指令去匹配控制点会匹配不上，真机上第一跑就表现为日志里的"读不到"）。
        if self.calibration.step(self.hardware.as_mut(), &hardware_snapshot, seq)
            && let Some(id) = self.calibration.active_control().map(str::to_string)
        {
            // 任务结束：把这个控制点复位成"未激活"。
            //
            // 刻意**忽略** `deactivate()` 返回的动作 —— 它会要求交还固件，
            // 而这里不该多写一次寄存器：复位状态之后，下一 tick 控制点会从
            // 硬件当前读数重新接管，中间不会有一拍的空档。
            if let Some(control) = self.controls.iter_mut().find(|control| control.config().id == id) {
                let _ = control.deactivate();
            }
        }

        // 3) 控制点：算 + 写
        //
        // 正在校准的那个控制点由扫描器驱动（见 2.5），这里只发布它的状态 ——
        // 这样校准期间**其它控制点照常按曲线工作**，而不是像以前那样没人管。
        let calibrating = self.calibration.active_control().map(str::to_string);
        let calibration_percent = self.calibration.status().map(|progress| progress.current_percent);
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
            if calibrating.as_deref() == Some(id.as_str()) {
                let hardware_percent = hardware_snapshot.controls.get(&id).copied().flatten();
                let rpm = paired_rpm
                    .as_ref()
                    .and_then(|rpm_id| hardware_snapshot.rpms.get(rpm_id))
                    .copied()
                    .flatten();
                control_snapshots.push(ControlSnapshot {
                    id,
                    name,
                    enabled,
                    manual,
                    command: calibration_percent,
                    hardware_percent,
                    rpm,
                    paired_rpm,
                    curve: curve_name,
                    external_override: false,
                    in_avoid: false,
                    activated: true,
                    calibration_valid,
                });
                continue;
            }

            let sample = curve_name.as_ref().and_then(|name| {
                curve_values.get(name).map(|value| CurveSample {
                    value: *value,
                    mode: modes.get(name).copied().unwrap_or_default(),
                })
            });
            let hardware_percent = hardware_snapshot.controls.get(&id).copied().flatten();
            let rpm =
                paired_rpm.as_ref().and_then(|rpm_id| hardware_snapshot.rpms.get(rpm_id)).copied().flatten();

            let step = if emergency && enabled {
                Step::Set { percent: 100.0, force: true }
            } else {
                control.step(ControlInput { curve: sample, hardware_percent, paired_rpm: rpm })
            };
            apply_control_step(self.hardware.as_mut(), &id, step, &mut errors);
            let command_out = if emergency && enabled { Some(100.0) } else { control.last_command() };

            control_snapshots.push(ControlSnapshot {
                id,
                name,
                enabled,
                manual,
                command: command_out,
                hardware_percent,
                rpm,
                paired_rpm,
                curve: curve_name,
                external_override: control.external_override(),
                in_avoid: control.in_avoid(),
                activated: control.is_activated() || (emergency && enabled),
                calibration_valid,
            });
        }

        // 4) 异常告警检测与发布快照
        let alerts = self.evaluate_alerts(&temps, &control_snapshots, calibrating.as_deref());
        let curves_snapshot =
            self.curves.iter().map(|curve| (curve.name().to_string(), curve.last())).collect();

        self.snapshot = Snapshot {
            seq,
            temps,
            rpms: hardware_snapshot.rpms,
            curves: curves_snapshot,
            controls: control_snapshots,
            calibration: self.calibration.status(),
            errors,
            emergency_mode: emergency,
            alerts,
        };
        &self.snapshot
    }

    fn evaluate_curves(
        &mut self,
        temps: &BTreeMap<SensorId, Option<f32>>,
        hardware_snapshot: &crate::hardware::HwSnapshot,
    ) -> BTreeMap<String, f32> {
        let mut curve_values: BTreeMap<String, f32> = BTreeMap::new();
        for &index in &self.curve_order {
            let name = self.curves[index].name().to_string();
            let input = CurveInput {
                temps,
                rpms: &hardware_snapshot.rpms,
                control_percent: &hardware_snapshot.controls,
                control_paired_rpm: &self.control_paired_rpm,
                curve_values: &curve_values,
            };
            if let Some(value) = self.curves[index].update(&input) {
                curve_values.insert(name, value);
            }
        }
        curve_values
    }

    fn evaluate_alerts(
        &mut self,
        temps: &BTreeMap<SensorId, Option<f32>>,
        control_snapshots: &[ControlSnapshot],
        calibrating: Option<&str>,
    ) -> Vec<EngineAlert> {
        let control_checks: Vec<ControlCheck> = control_snapshots
            .iter()
            .zip(self.controls.iter())
            .map(|(snap, runtime)| ControlCheck {
                id: snap.id.clone(),
                name: snap.name.clone(),
                enabled: snap.enabled,
                command: snap.command,
                rpm: snap.rpm,
                start_percent: runtime.config().start_percent,
                calibrating: calibrating == Some(snap.id.as_str()),
            })
            .collect();
        self.safety.collect_alerts(&self.config.safety, temps, &control_checks)
    }

    // ------------------------------------------------------------ 校准

    /// 开始校准一个控制点。
    ///
    /// 校准期间该控制点由扫描器驱动，**其它控制点照常按曲线工作**。
    /// 进度通过快照发布（[`Snapshot::calibration`]），结果用
    /// [`Engine::take_calibration_result`] 取。
    pub fn start_calibration(
        &mut self,
        control_id: &str,
        options: ScannerOptions,
    ) -> Result<(), EngineError> {
        let Some(target) = self.controls.iter().find(|control| control.config().id == control_id) else {
            return Err(EngineError::UnknownControl(control_id.to_string()));
        };
        let Some(paired_rpm) = target.config().paired_rpm.clone() else {
            return Err(EngineError::NoPairedSensor { control: control_id.to_string() });
        };

        self.calibration.start(
            self.hardware.as_mut(),
            control_id.to_string(),
            paired_rpm,
            options,
            self.snapshot.seq,
        )?;

        // 把这个控制点复位成"未激活"：校准期间它不再走曲线，结束后从硬件
        // 当前读数重新接管（而不是从一个可能已经过时的旧指令继续）。
        // 这里同样忽略返回的动作，不多写一次寄存器。
        if let Some(control) = self.controls.iter_mut().find(|control| control.config().id == control_id) {
            let _ = control.deactivate();
        }
        Ok(())
    }

    /// 正在进行的校准任务的进度。
    #[must_use]
    pub fn calibration_status(&self) -> Option<CalibrationProgress> {
        self.calibration.status()
    }

    /// 取消正在进行的校准。返回是否真的有任务被取消。
    pub fn cancel_calibration(&mut self) -> bool {
        let cancelled = self.calibration.cancel();
        if cancelled && let Some(id) = self.calibration.active_control().map(str::to_string) {
            let _ = id;
        }
        cancelled
    }

    /// 取走已结束的校准结果（取过就没了）。
    pub fn take_calibration_result(&mut self) -> Option<CalibrationResult> {
        self.calibration.take_result()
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

    /// 开关"检测到外部篡改时主动抢回控制权"。
    pub fn set_force_apply(&mut self, control_id: &str, force_apply: bool) -> bool {
        self.mutate_control(control_id, |cfg| cfg.force_apply = force_apply)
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
        let index = index_by_name(&names);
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
        let index = index_by_name(&names);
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

    /// 把**一个**控制点交还固件（其它控制点不受影响）。
    ///
    /// 用于"这一路我想让 BIOS 自己管"的场景 —— 与 `restore_all` 的区别是它只
    /// 碰一个控制点。返回 `false` 表示没有这个控制点。
    pub fn restore_control(&mut self, control_id: &str) -> bool {
        let Some(control) = self.controls.iter_mut().find(|c| c.config().id == control_id) else {
            return false;
        };
        control.deactivate();
        let id = control.config().id.clone();
        let _ = self.hardware.restore_default(&id);
        true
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

fn apply_control_step(hardware: &mut dyn Hardware, id: &SensorId, step: Step, errors: &mut Vec<String>) {
    match step {
        Step::Idle => {}
        Step::RestoreDefault => {
            if let Err(error) = hardware.restore_default(id) {
                errors.push(format!("{id}: 交还固件失败：{error}"));
            }
        }
        Step::Set { percent, force } => {
            if let Err(error) = hardware.set_percent(id, percent, force) {
                errors.push(format!("{id}: 写入 {percent:.1}% 失败：{error}"));
            }
        }
    }
}
