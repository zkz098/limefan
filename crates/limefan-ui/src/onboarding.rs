// SPDX-License-Identifier: GPL-3.0-or-later
//! UI 首次引导向导的纯逻辑：硬件检测摘要与一键推荐配置生成（全平台可单测）。

use limefan_config::{CurveEntry, LimefanConfig, SensorOverride, classify_sensor_suspect};
use limefan_core::{
    ChannelRole, CommandMode, ControlConfig, CurveConfig, CurvePoint, FlatConfig, GraphConfig,
    HysteresisConfig, LinearConfig, MixConfig, MixFunction, SensorKind, infer_role_from_name_and_rpm,
};
use limefan_engine::Snapshot;

use crate::ui::OnboardingSummary;

/// 根据当前引擎快照生成引导向导摘要。
#[must_use]
pub fn summarize_onboarding(snapshot: &Snapshot) -> OnboardingSummary {
    let mut valid_temp_count = 0i32;
    let mut suspect_sensor_count = 0i32;

    for (id, value) in &snapshot.temps {
        if classify_sensor_suspect(id, id, SensorKind::Temperature, *value).is_some() {
            suspect_sensor_count += 1;
        } else {
            valid_temp_count += 1;
        }
    }
    for (id, value) in &snapshot.rpms {
        if classify_sensor_suspect(id, id, SensorKind::Rpm, *value).is_some() {
            suspect_sensor_count += 1;
        }
    }

    let mut pump_count = 0i32;
    let mut unconnected_count = 0i32;
    let mut first_control_id = String::new();

    for ctrl in &snapshot.controls {
        let gpu = is_gpu_control(&ctrl.id);
        let role = if gpu { None } else { infer_role_from_name_and_rpm(&ctrl.name, ctrl.rpm) };
        match role {
            Some(ChannelRole::Pump) => pump_count += 1,
            Some(ChannelRole::Unconnected) => unconnected_count += 1,
            _ => {
                if first_control_id.is_empty() && !gpu {
                    first_control_id = ctrl.id.clone();
                }
            }
        }
    }
    if first_control_id.is_empty()
        && let Some(first) = snapshot.controls.first()
    {
        first_control_id = first.id.clone();
    }

    let cpu_source = pick_cpu_temp(snapshot).unwrap_or_default();
    let board_source = pick_board_temp(snapshot).unwrap_or_default();

    OnboardingSummary {
        valid_temp_count,
        suspect_sensor_count,
        control_count: snapshot.controls.len() as i32,
        pump_count,
        unconnected_count,
        cpu_source: cpu_source.into(),
        board_source: board_source.into(),
        first_control_id: first_control_id.into(),
    }
}

/// 根据当前快照一键生成推荐初始配置（含自动过滤伪传感器、识别水泵与跳过空通道）。
#[must_use]
pub fn build_onboarding_config(snapshot: &Snapshot, include_gpu: bool, hide_suspect: bool) -> LimefanConfig {
    let mut curves = Vec::new();
    let mut referenced = Vec::new();

    let cpu_pick = pick_cpu_temp(snapshot);
    let board_pick = pick_board_temp(snapshot);

    if let Some(cpu_id) = &cpu_pick {
        curves.push(CurveEntry::new(
            "CPU",
            CurveConfig::Graph(GraphConfig {
                points: vec![
                    CurvePoint::new(40.0, 20.0),
                    CurvePoint::new(60.0, 45.0),
                    CurvePoint::new(72.0, 70.0),
                    CurvePoint::new(85.0, 100.0),
                ],
                temperature_source: cpu_id.clone(),
                hysteresis: HysteresisConfig::default(),
            }),
        ));
        referenced.push("CPU".to_string());
    }

    if let Some(board_id) = &board_pick {
        curves.push(CurveEntry::new(
            "Board",
            CurveConfig::Linear(LinearConfig {
                min_temp: 35.0,
                max_temp: 65.0,
                min_speed: 30.0,
                max_speed: 80.0,
                temperature_source: board_id.clone(),
                hysteresis: HysteresisConfig::default(),
            }),
        ));
        referenced.push("Board".to_string());
    }

    let default_curve = match referenced.len() {
        0 => None,
        1 => Some(referenced[0].clone()),
        _ => {
            curves.push(CurveEntry::new(
                "Case",
                CurveConfig::Mix(MixConfig { function: MixFunction::Max, curves: referenced.clone() }),
            ));
            Some("Case".to_string())
        }
    };

    let mut pump_curve_added = false;
    let controls: Vec<ControlConfig> = snapshot
        .controls
        .iter()
        .map(|ctrl| {
            let gpu = is_gpu_control(&ctrl.id);
            let role = if gpu { None } else { infer_role_from_name_and_rpm(&ctrl.name, ctrl.rpm) };
            let is_unconnected = role == Some(ChannelRole::Unconnected);
            let is_pump = role == Some(ChannelRole::Pump);

            if is_pump && !pump_curve_added {
                pump_curve_added = true;
                let pump_cfg = if let Some(cpu_id) = &cpu_pick {
                    CurveConfig::Graph(GraphConfig {
                        points: vec![
                            CurvePoint::new(40.0, 60.0),
                            CurvePoint::new(65.0, 80.0),
                            CurvePoint::new(80.0, 100.0),
                        ],
                        temperature_source: cpu_id.clone(),
                        hysteresis: HysteresisConfig::default(),
                    })
                } else {
                    CurveConfig::Flat(FlatConfig { percent: 75.0 })
                };
                curves.push(CurveEntry { name: "Pump".into(), mode: CommandMode::Percent, config: pump_cfg });
            }

            let curve = if is_pump { Some("Pump".to_string()) } else { default_curve.clone() };
            let mut entry = ControlConfig::new(ctrl.id.clone(), ctrl.name.clone());
            entry.enabled = curve.is_some() && !is_unconnected && (include_gpu || !gpu);
            entry.curve = curve;
            entry
        })
        .collect();

    let sensor_overrides = if hide_suspect { collect_suspect_overrides(snapshot) } else { Vec::new() };

    LimefanConfig { curves, controls, sensor_overrides, ..Default::default() }
}

fn collect_suspect_overrides(snapshot: &Snapshot) -> Vec<SensorOverride> {
    let mut sensor_overrides = Vec::new();
    for (id, value) in &snapshot.temps {
        if classify_sensor_suspect(id, id, SensorKind::Temperature, *value).is_some() {
            sensor_overrides.push(SensorOverride { id: id.clone(), name: None, hidden: true });
        }
    }
    for (id, value) in &snapshot.rpms {
        if classify_sensor_suspect(id, id, SensorKind::Rpm, *value).is_some() {
            sensor_overrides.push(SensorOverride { id: id.clone(), name: None, hidden: true });
        }
    }
    sensor_overrides
}

fn is_gpu_control(id: &str) -> bool {
    id.starts_with("/gpu-") || id.contains("/gpu/")
}

fn pick_cpu_temp(snapshot: &Snapshot) -> Option<String> {
    snapshot
        .temps
        .iter()
        .filter(|(id, v)| classify_sensor_suspect(id, id, SensorKind::Temperature, **v).is_none())
        .find(|(id, _)| {
            let lower = id.to_ascii_lowercase();
            lower.contains("amdcpu")
                || lower.contains("intelcpu")
                || lower.contains("k10temp")
                || lower.contains("coretemp")
                || lower.contains("/cpu")
        })
        .map(|(id, _)| id.clone())
}

fn pick_board_temp(snapshot: &Snapshot) -> Option<String> {
    snapshot
        .temps
        .iter()
        .filter(|(id, v)| classify_sensor_suspect(id, id, SensorKind::Temperature, **v).is_none())
        .find(|(id, _)| {
            let lower = id.to_ascii_lowercase();
            lower.starts_with("/lpc/") || lower.starts_with("/hwmon/")
        })
        .map(|(id, _)| id.clone())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use limefan_engine::ControlSnapshot;

    use super::*;

    fn sample_snapshot() -> Snapshot {
        let mut temps = BTreeMap::new();
        temps.insert("/amdcpu/0/temperature/2".into(), Some(55.0));
        temps.insert("/lpc/nct6701d/0/temperature/1".into(), Some(38.0));
        temps.insert("/lpc/nct6701d/0/temperature/3".into(), Some(3.0)); // floating
        temps.insert("/memory/dimm/1/temperature/1".into(), Some(0.2)); // SPD limit

        let mut rpms = BTreeMap::new();
        rpms.insert("/lpc/nct6701d/0/fan/0".into(), Some(1050.0));
        rpms.insert("/lpc/nct6701d/0/fan/4".into(), Some(0.0)); // unconnected
        rpms.insert("/lpc/nct6701d/0/fan/6".into(), Some(2800.0)); // pump

        let controls = vec![
            ControlSnapshot {
                id: "/lpc/nct6701d/0/control/0".into(),
                name: "Fan #1".into(),
                enabled: false,
                curve: None,
                manual: false,
                command: None,
                hardware_percent: Some(30.0),
                rpm: Some(1050.0),
                activated: false,
                external_override: false,
                in_avoid: false,
                paired_rpm: None,
                calibration_valid: true,
            },
            ControlSnapshot {
                id: "/lpc/nct6701d/0/control/4".into(),
                name: "Fan #5".into(),
                enabled: false,
                curve: None,
                manual: false,
                command: None,
                hardware_percent: Some(60.0),
                rpm: Some(0.0),
                activated: false,
                external_override: false,
                in_avoid: false,
                paired_rpm: None,
                calibration_valid: true,
            },
            ControlSnapshot {
                id: "/lpc/nct6701d/0/control/6".into(),
                name: "AIO Pump".into(),
                enabled: false,
                curve: None,
                manual: false,
                command: None,
                hardware_percent: Some(90.0),
                rpm: Some(2800.0),
                activated: false,
                external_override: false,
                in_avoid: false,
                paired_rpm: None,
                calibration_valid: true,
            },
            ControlSnapshot {
                id: "/gpu-nvidia/0/control/0".into(),
                name: "NVIDIA GPU #0 Fan".into(),
                enabled: false,
                curve: None,
                manual: false,
                command: None,
                hardware_percent: Some(0.0),
                rpm: Some(0.0),
                activated: false,
                external_override: false,
                in_avoid: false,
                paired_rpm: None,
                calibration_valid: true,
            },
        ];

        Snapshot {
            seq: 1,
            temps,
            rpms,
            controls,
            curves: BTreeMap::new(),
            calibration: None,
            emergency_mode: false,
            errors: Vec::new(),
            alerts: Vec::new(),
        }
    }

    #[test]
    fn summarizes_and_builds_clean_onboarding_config() {
        let snap = sample_snapshot();
        let summary = summarize_onboarding(&snap);
        assert_eq!(summary.valid_temp_count, 2);
        assert_eq!(summary.suspect_sensor_count, 3);
        assert_eq!(summary.pump_count, 1);
        assert_eq!(summary.unconnected_count, 1);
        assert_eq!(summary.cpu_source.as_str(), "/amdcpu/0/temperature/2");
        assert_eq!(summary.board_source.as_str(), "/lpc/nct6701d/0/temperature/1");

        let cfg = build_onboarding_config(&snap, false, true);
        assert!(cfg.curve("CPU").is_some());
        assert!(cfg.curve("Board").is_some());
        assert!(cfg.curve("Case").is_some());
        assert!(cfg.curve("Pump").is_some());
        assert!(cfg.is_hidden("/memory/dimm/1/temperature/1"));
        assert!(cfg.is_hidden("/lpc/nct6701d/0/temperature/3"));
        assert!(cfg.is_hidden("/lpc/nct6701d/0/fan/4"));

        let fan0 = cfg.controls.iter().find(|c| c.id.ends_with("/control/0")).unwrap();
        let fan4 = cfg.controls.iter().find(|c| c.id.ends_with("/control/4")).unwrap();
        let pump = cfg.controls.iter().find(|c| c.id.ends_with("/control/6")).unwrap();
        let gpu = cfg.controls.iter().find(|c| c.id.starts_with("/gpu-nvidia/")).unwrap();
        assert!(fan0.enabled);
        assert!(!fan4.enabled);
        assert!(pump.enabled);
        assert_eq!(pump.curve.as_deref(), Some("Pump"));
        assert!(!gpu.enabled);
    }
}
