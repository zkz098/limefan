// SPDX-License-Identifier: GPL-3.0-or-later

use crate::*;

/// 按本机硬件生成一份"能跑起来"的配置。
///
/// 目标不是生成一份完美的配置，而是**把用户从抄 id 里解放出来**：
/// 挑一个 CPU 温度源、一个主板温度源，全部控制点绑到两者的较大者。
/// 用户随后只需要按实际接线调曲线。
/// `adopt` 的结果：配置 + "它挑了哪个温度源"（generic 名字下用户看不出来）。
pub(crate) struct AdoptResult {
    pub(crate) config: LimefanConfig,
    pub(crate) cpu_source: Option<String>,
    pub(crate) board_source: Option<String>,
    pub(crate) pump_controls: Vec<String>,
    pub(crate) unconnected_controls: Vec<String>,
}

pub(crate) fn adopt_config(hardware: &mut dyn Hardware, include_gpu: bool) -> AdoptResult {
    let sensors = hardware.sensors();
    let controls = hardware.controls();
    let snapshot = hardware.refresh().ok();
    adopt_config_from_parts(&sensors, &controls, snapshot.as_ref(), include_gpu)
}

pub(crate) fn adopt_config_from_parts(
    sensors: &[limefan_engine::SensorInfo],
    controls: &[limefan_engine::ControlInfo],
    snapshot: Option<&limefan_engine::HwSnapshot>,
    include_gpu: bool,
) -> AdoptResult {
    let mut curves = Vec::new();
    let mut referenced = Vec::new();

    let cpu_pick = pick_temperature(sensors, TemperatureRole::Cpu).map(|sensor| sensor.id.clone());
    let board_pick = pick_temperature(sensors, TemperatureRole::Board).map(|sensor| sensor.id.clone());

    if let Some(cpu) = pick_temperature(sensors, TemperatureRole::Cpu) {
        curves.push(limefan_config::CurveEntry {
            name: "CPU".into(),
            mode: limefan_core::CommandMode::Percent,
            config: limefan_core::CurveConfig::Graph(limefan_core::GraphConfig {
                points: vec![
                    limefan_core::CurvePoint::new(40.0, 20.0),
                    limefan_core::CurvePoint::new(60.0, 45.0),
                    limefan_core::CurvePoint::new(70.0, 70.0),
                    limefan_core::CurvePoint::new(85.0, 100.0),
                ],
                temperature_source: cpu.id.clone(),
                hysteresis: limefan_core::HysteresisConfig::default(),
            }),
        });
        referenced.push("CPU".to_string());
    }
    if let Some(board) = pick_temperature(sensors, TemperatureRole::Board) {
        curves.push(limefan_config::CurveEntry {
            name: "Board".into(),
            mode: limefan_core::CommandMode::Percent,
            config: limefan_core::CurveConfig::Linear(limefan_core::LinearConfig {
                min_temp: 35.0,
                max_temp: 65.0,
                min_speed: 30.0,
                max_speed: 80.0,
                temperature_source: board.id.clone(),
                hysteresis: limefan_core::HysteresisConfig::default(),
            }),
        });
        referenced.push("Board".to_string());
    }

    let default_curve = match referenced.len() {
        0 => None,
        1 => Some(referenced[0].clone()),
        _ => {
            curves.push(limefan_config::CurveEntry {
                name: "Case".into(),
                mode: limefan_core::CommandMode::Percent,
                config: limefan_core::CurveConfig::Mix(limefan_core::MixConfig {
                    function: limefan_core::MixFunction::Max,
                    curves: referenced.clone(),
                }),
            });
            Some("Case".to_string())
        }
    };

    let mut pump_controls = Vec::new();
    let mut unconnected_controls = Vec::new();
    let mut pump_curve_added = false;

    // 默认**不启用 GPU 控制点**：显卡风扇的控制通路（NVAPI/ADLX）与主板完全不同，
    // 有各自的最小占空比、0-RPM 交还逻辑，而且我们还没在真机上验证过。
    // 第一次上机应当只碰主板风扇；想带上 GPU 用 `--include-gpu`。
    let configs = controls
        .iter()
        .map(|control| {
            let gpu = is_gpu_control(&control.id);
            let current_rpm = snapshot.and_then(|snap| {
                control.paired_rpm.as_ref().and_then(|rpm_id| snap.rpms.get(rpm_id).copied().flatten())
            });
            let role = if gpu {
                None
            } else {
                limefan_core::infer_role_from_name_and_rpm(&control.name, current_rpm)
            };
            let is_unconnected = role == Some(limefan_core::ChannelRole::Unconnected);
            let is_pump = role == Some(limefan_core::ChannelRole::Pump);
            if is_unconnected {
                unconnected_controls.push(control.id.clone());
            } else if is_pump {
                pump_controls.push(control.id.clone());
                if !pump_curve_added {
                    pump_curve_added = true;
                    let pump_config = if let Some(cpu_id) = &cpu_pick {
                        limefan_core::CurveConfig::Graph(limefan_core::GraphConfig {
                            points: vec![
                                limefan_core::CurvePoint::new(40.0, 60.0),
                                limefan_core::CurvePoint::new(65.0, 80.0),
                                limefan_core::CurvePoint::new(80.0, 100.0),
                            ],
                            temperature_source: cpu_id.clone(),
                            hysteresis: limefan_core::HysteresisConfig::default(),
                        })
                    } else {
                        limefan_core::CurveConfig::Flat(limefan_core::FlatConfig { percent: 75.0 })
                    };
                    curves.push(limefan_config::CurveEntry {
                        name: "Pump".into(),
                        mode: limefan_core::CommandMode::Percent,
                        config: pump_config,
                    });
                }
            }
            let assigned_curve = if is_pump { Some("Pump".to_string()) } else { default_curve.clone() };
            limefan_core::ControlConfig {
                id: control.id.clone(),
                name: control.name.clone(),
                enabled: assigned_curve.is_some() && !is_unconnected && (include_gpu || !gpu),
                curve: assigned_curve,
                paired_rpm: control.paired_rpm.clone(),
                ..Default::default()
            }
        })
        .collect();

    let sensor_overrides = collect_suspect_overrides(sensors, snapshot);

    AdoptResult {
        config: LimefanConfig { curves, controls: configs, sensor_overrides, ..Default::default() },
        cpu_source: cpu_pick,
        board_source: board_pick,
        pump_controls,
        unconnected_controls,
    }
}

fn collect_suspect_overrides(
    sensors: &[limefan_engine::SensorInfo],
    snapshot: Option<&limefan_engine::HwSnapshot>,
) -> Vec<limefan_config::SensorOverride> {
    let Some(snap) = snapshot else {
        return Vec::new();
    };
    let mut overrides = Vec::new();
    for sensor in sensors {
        let reading = match sensor.kind {
            limefan_core::SensorKind::Temperature => snap.temps.get(&sensor.id).copied().flatten(),
            limefan_core::SensorKind::Rpm => snap.rpms.get(&sensor.id).copied().flatten(),
            limefan_core::SensorKind::Control => snap.controls.get(&sensor.id).copied().flatten(),
            limefan_core::SensorKind::Other => None,
        };
        if limefan_config::classify_sensor_suspect(&sensor.id, &sensor.name, sensor.kind, reading).is_some() {
            overrides.push(limefan_config::SensorOverride {
                id: sensor.id.clone(),
                name: None,
                hidden: true,
            });
        }
    }
    overrides
}

/// 这个控制点是不是显卡风扇。
///
/// 按 id 前缀判断而不是看名字：`/gpu-nvidia/0/control/1`、`/gpu-amd/0/control/0`。
/// 名字是厂商型号，不可靠（也可能被用户改名）。
pub(crate) fn is_gpu_control(id: &str) -> bool {
    id.starts_with("/gpu-") || id.contains("/gpu/")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TemperatureRole {
    Cpu,
    Board,
}

/// 从一堆温度源里挑一个最像"CPU"或"主板"的。
///
/// 打分而不是硬编码 id，因为 LHM 的命名在不同平台上不一样
/// （`/amdcpu/0/temperature/2`、`/intelcpu/0/temperature/0`、
/// 主板是 `/lpc/nct6687d/temperature/0` 或 `/lpc/it8688e/temperature/1`……）。
pub(crate) fn pick_temperature(
    sensors: &[limefan_engine::SensorInfo],
    role: TemperatureRole,
) -> Option<&limefan_engine::SensorInfo> {
    let mut best: Option<&limefan_engine::SensorInfo> = None;
    let mut best_score = 0;
    for sensor in sensors.iter().filter(|sensor| sensor.kind == limefan_core::SensorKind::Temperature) {
        let value = score_temperature_sensor(sensor, role);
        if value > best_score {
            best_score = value;
            best = Some(sensor);
        }
    }
    best
}

fn score_temperature_sensor(sensor: &limefan_engine::SensorInfo, role: TemperatureRole) -> i32 {
    let id = sensor.id.to_ascii_lowercase();
    let name = sensor.name.to_ascii_lowercase();
    let base = if id.contains("gpu") || name.contains("gpu") { -50 } else { 0 };
    base + match role {
        TemperatureRole::Cpu => score_cpu_sensor(&id, &name),
        TemperatureRole::Board => score_board_sensor(&id, &name),
    }
}

fn score_cpu_sensor(id: &str, name: &str) -> i32 {
    let mut score = 0;
    if id.starts_with("/amdcpu/") || id.starts_with("/intelcpu/") {
        score += 100;
    }
    if name.contains("package") {
        score += 30;
    }
    if name.contains("tctl") || name.contains("tdie") {
        score += 25;
    }
    if name.contains("core") {
        score += 15;
    }
    if id.contains("temperature/0") {
        score += 5;
    }
    score
}

fn score_board_sensor(id: &str, name: &str) -> i32 {
    let mut score = 0;
    if id.starts_with("/lpc/") {
        score += 100;
    }
    if name.contains("system") || name.contains("motherboard") {
        score += 30;
    }
    if name.contains("chipset") {
        score += 20;
    }
    score
}

// ------------------------------------------------------------------ calibrate
