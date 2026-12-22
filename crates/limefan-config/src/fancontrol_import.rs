// SPDX-License-Identifier: GPL-3.0-or-later
//! FanControl `userConfig.json` 导入器。
//!
//! 依据公开的 JSON 配置结构，将 FanControl 的 `Main` 节点（`Controls`、`Curves`、
//! `CustomSensors`、隐藏/改名传感器）转换为原生 [`LimefanConfig`]。
//!
//! 容错原则：单个无法识别的曲线或传感器不会中断整个导入，而是记录到
//! [`ImportReport::warnings`] 中，其余有效项照常导入。

use std::path::{Path, PathBuf};

use limefan_core::{
    AutoConfig, CalibrationPoint, CommandMode, ControlConfig, CurveConfig, CurvePoint, CustomSensorConfig,
    FlatConfig, GraphConfig, HysteresisConfig, LinearConfig, MixConfig, MixFunction, SyncConfig,
    TriggerConfig,
};
use serde_json::Value;

use crate::model::{CurveEntry, CustomSensorEntry, LimefanConfig, SensorOverride};

/// 导入结果与摘要报告。
#[derive(Debug, Clone, PartialEq)]
pub struct ImportReport {
    pub config: LimefanConfig,
    pub warnings: Vec<String>,
    pub imported_curves: usize,
    pub imported_controls: usize,
    pub imported_custom_sensors: usize,
    pub imported_overrides: usize,
}

/// 从文件路径读取并导入 FanControl `userConfig.json`。
pub fn import_fancontrol_file(path: &Path) -> Result<ImportReport, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("无法读取 FanControl 配置文件 {}：{e}", path.display()))?;
    import_fancontrol_json(&raw)
}

/// 从 JSON 文本导入 FanControl `userConfig.json`。
pub fn import_fancontrol_json(raw: &str) -> Result<ImportReport, String> {
    let root: Value = serde_json::from_str(raw).map_err(|e| format!("JSON 解析失败：{e}"))?;
    let main = root.get("Main").unwrap_or(&root);

    let mut config = LimefanConfig::empty();
    let mut warnings = Vec::new();

    collect_section(main, "CustomSensors", parse_custom_sensor, &mut config.custom_sensors, &mut warnings);
    collect_section(main, "Curves", parse_curve, &mut config.curves, &mut warnings);
    collect_section(main, "Controls", parse_control, &mut config.controls, &mut warnings);
    collect_overrides(main, &mut config.sensor_overrides);

    let report = ImportReport {
        imported_curves: config.curves.len(),
        imported_controls: config.controls.len(),
        imported_custom_sensors: config.custom_sensors.len(),
        imported_overrides: config.sensor_overrides.len(),
        config,
        warnings,
    };
    Ok(report)
}

fn collect_section<T>(
    main: &Value,
    key: &str,
    parser: fn(&Value) -> Result<T, String>,
    out: &mut Vec<T>,
    warnings: &mut Vec<String>,
) {
    let Some(items) = main.get(key).and_then(Value::as_array) else {
        return;
    };
    for item in items {
        match parser(item) {
            Ok(entry) => out.push(entry),
            Err(msg) => warnings.push(msg),
        }
    }
}

fn collect_overrides(main: &Value, out: &mut Vec<SensorOverride>) {
    for key in ["Sensors", "FanSensors"] {
        if let Some(sensors) = main.get(key).and_then(Value::as_array) {
            out.extend(sensors.iter().filter_map(parse_sensor_override));
        }
    }
}

fn parse_custom_sensor(v: &Value) -> Result<CustomSensorEntry, String> {
    let name = first_str(v, &["Name", "NickName"]).unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return Err("跳过一个缺少名称的 FanControl 自定义传感器".into());
    }
    let kind_raw = first_str(v, &["$type", "Type", "Kind"]).unwrap_or_default().to_ascii_lowercase();

    let cfg = if kind_raw.contains("timeaverage") {
        let sensor = extract_sensor_id(v, &["SelectedTempSource", "TemperatureSource", "Sensor"])
            .ok_or_else(|| format!("自定义传感器 `{name}` 缺少温度源"))?;
        let window = first_u32(v, &["Time", "Window", "Seconds"]).unwrap_or(10).max(1);
        CustomSensorConfig::TimeAverage { sensor, window }
    } else if kind_raw.contains("offset") {
        let sensor = extract_sensor_id(v, &["SelectedTempSource", "TemperatureSource", "Sensor"])
            .ok_or_else(|| format!("自定义传感器 `{name}` 缺少温度源"))?;
        let offset = first_f32(v, &["Offset", "SelectedOffset"]).unwrap_or(0.0);
        let proportional = first_bool(v, &["IsProportional", "Proportional"]).unwrap_or(false);
        CustomSensorConfig::Offset { sensor, offset, proportional }
    } else if kind_raw.contains("file") {
        let path = first_str(v, &["Path", "FilePath"])
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("文件传感器 `{name}` 缺少路径"))?;
        CustomSensorConfig::File { path: PathBuf::from(path) }
    } else if kind_raw.contains("mix") || v.get("SelectedTempSources").is_some() {
        let sensors = extract_sensor_id_list(v, &["SelectedTempSources", "Sensors"]);
        if sensors.is_empty() {
            return Err(format!("混合传感器 `{name}` 没有引用任何下层传感器"));
        }
        let function = parse_mix_function(v);
        let allow_missing = first_bool(v, &["IgnoreNull", "AllowMissing"]).unwrap_or(true);
        CustomSensorConfig::Mix { function, sensors, allow_missing }
    } else {
        return Err(format!("暂不支持的 FanControl 自定义传感器 `{name}`（类型：{kind_raw}）"));
    };

    Ok(CustomSensorEntry::new(name, cfg))
}

fn parse_curve(v: &Value) -> Result<CurveEntry, String> {
    let name = first_str(v, &["Name"]).unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return Err("跳过一条缺少名称的 FanControl 曲线".into());
    }
    let kind_raw = first_str(v, &["$type", "Type", "Kind"]).unwrap_or_default().to_ascii_lowercase();
    let mode = match first_str(v, &["CommandMode", "Mode"]).unwrap_or_default().to_ascii_lowercase().as_str()
    {
        "rpm" | "1" => CommandMode::Rpm,
        _ => CommandMode::Percent,
    };

    let config = if kind_raw.contains("graph") || v.get("Points").is_some() {
        CurveConfig::Graph(GraphConfig {
            points: parse_curve_points(v),
            temperature_source: extract_sensor_id(v, &["SelectedTempSource", "TemperatureSource"])
                .unwrap_or_default(),
            hysteresis: parse_hysteresis(v),
        })
    } else if kind_raw.contains("linear") {
        CurveConfig::Linear(LinearConfig {
            min_temp: first_f32(v, &["MinimumTemperature", "MinTemp"]).unwrap_or(35.0),
            max_temp: first_f32(v, &["MaximumTemperature", "MaxTemp"]).unwrap_or(75.0),
            min_speed: first_f32(v, &["MinimumFanSpeed", "MinSpeed"]).unwrap_or(25.0),
            max_speed: first_f32(v, &["MaximumFanSpeed", "MaxSpeed"]).unwrap_or(90.0),
            temperature_source: extract_sensor_id(v, &["SelectedTempSource", "TemperatureSource"])
                .unwrap_or_default(),
            hysteresis: parse_hysteresis(v),
        })
    } else if kind_raw.contains("mix") {
        let curves = extract_name_list(v, &["SelectedFanCurves", "Curves"]);
        CurveConfig::Mix(MixConfig { function: parse_mix_function(v), curves })
    } else if kind_raw.contains("trigger") {
        CurveConfig::Trigger(TriggerConfig {
            idle_temp: first_f32(v, &["IdleTemperature", "IdleTemp"]).unwrap_or(40.0),
            load_temp: first_f32(v, &["LoadTemperature", "LoadTemp"]).unwrap_or(70.0),
            idle_speed: first_f32(v, &["IdleFanSpeed", "IdleSpeed"]).unwrap_or(30.0),
            load_speed: first_f32(v, &["LoadFanSpeed", "LoadSpeed"]).unwrap_or(80.0),
            temperature_source: extract_sensor_id(v, &["SelectedTempSource", "TemperatureSource"])
                .unwrap_or_default(),
            response_up_ticks: first_u32(v, &["ResponseTime", "ResponseUpTicks"]).unwrap_or(1).max(1),
            response_down_ticks: first_u32(v, &["ResponseTimeDown", "ResponseDownTicks"]).unwrap_or(1).max(1),
        })
    } else if kind_raw.contains("flat") {
        CurveConfig::Flat(FlatConfig {
            percent: first_f32(v, &["Value", "Percent", "SelectedValue"]).unwrap_or(50.0),
        })
    } else if kind_raw.contains("sync") {
        CurveConfig::Sync(SyncConfig {
            control: extract_sensor_id(v, &["SelectedControl", "Control"]).unwrap_or_default(),
            offset: first_f32(v, &["SelectedOffset", "Offset"]).unwrap_or(0.0),
            proportional: first_bool(v, &["IsProportional", "Proportional"]).unwrap_or(false),
        })
    } else if kind_raw.contains("auto") || kind_raw.contains("target") {
        CurveConfig::Auto(AutoConfig {
            idle_temp: first_f32(v, &["IdleTemperature", "IdleTemp"]).unwrap_or(40.0),
            load_temp: first_f32(v, &["LoadTemperature", "LoadTemp"]).unwrap_or(70.0),
            min_speed: first_f32(v, &["MinimumFanSpeed", "MinSpeed"]).unwrap_or(30.0),
            max_speed: first_f32(v, &["MaximumFanSpeed", "MaxSpeed"]).unwrap_or(90.0),
            step: first_f32(v, &["Step"]).unwrap_or(2.0),
            deadband: first_f32(v, &["Deadband"]).unwrap_or(3.0),
            response_ticks: first_u32(v, &["ResponseTime", "ResponseTicks"]).unwrap_or(2).max(1),
            temperature_source: extract_sensor_id(v, &["SelectedTempSource", "TemperatureSource"])
                .unwrap_or_default(),
        })
    } else {
        return Err(format!("暂不支持的 FanControl 曲线 `{name}`（类型：{kind_raw}）"));
    };

    Ok(CurveEntry::new(name, config).with_mode(mode))
}

fn parse_control(v: &Value) -> Result<ControlConfig, String> {
    let id = first_str(v, &["Identifier", "Id"]).unwrap_or_default().trim().to_string();
    if id.is_empty() {
        return Err("跳过一个缺少 Identifier 的 FanControl 控制点".into());
    }
    let name = first_str(v, &["NickName", "Name"]).unwrap_or(&id).trim().to_string();
    let curve = extract_ref_name(v, &["SelectedFanCurve", "Curve"]);
    let paired_rpm = extract_sensor_id(v, &["PairedFanSensor", "PairedRpm"]);

    let mut cfg = ControlConfig::new(id, name);
    cfg.enabled = first_bool(v, &["Enable", "Enabled"]).unwrap_or(false);
    cfg.curve = curve;
    cfg.manual = first_bool(v, &["ManualControl", "Manual"]).unwrap_or(false);
    cfg.manual_percent = first_f32(v, &["ManualControlValue", "ManualPercent"]).unwrap_or(50.0);
    cfg.offset = first_f32(v, &["SelectedOffset", "Offset"]).unwrap_or(0.0);
    cfg.minimum_percent = first_f32(v, &["MinimumPercent"]).unwrap_or(0.0);
    cfg.start_percent = first_f32(v, &["SelectedStart", "StartPercent"]).unwrap_or(0.0);
    cfg.stop_percent = first_f32(v, &["SelectedStop", "StopPercent"]).unwrap_or(0.0);
    cfg.step_up = first_f32(v, &["StepUp", "Step"]).unwrap_or(8.0);
    cfg.step_down = first_f32(v, &["StepDown", "Step"]).unwrap_or(8.0);
    cfg.force_apply = first_bool(v, &["ForceApply"]).unwrap_or(false);
    cfg.paired_rpm = paired_rpm;
    cfg.calibration = parse_calibration_points(v);
    Ok(cfg)
}

fn parse_sensor_override(v: &Value) -> Option<SensorOverride> {
    let id = first_str(v, &["Identifier", "Id"])?.trim();
    if id.is_empty() {
        return None;
    }
    let hidden = first_bool(v, &["IsHidden", "Hidden"]).unwrap_or(false);
    let nickname = first_str(v, &["NickName"]).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    if !hidden && nickname.is_none() {
        return None;
    }
    Some(SensorOverride { id: id.to_string(), name: nickname, hidden })
}

fn parse_hysteresis(v: &Value) -> HysteresisConfig {
    let up = first_f32(v, &["Hysteresis", "HysteresisUp"]).unwrap_or(2.0);
    let down = first_f32(v, &["HysteresisDown", "Hysteresis"]).unwrap_or(up);
    let resp_up = first_u32(v, &["ResponseTime", "ResponseUpTicks"]).unwrap_or(1).max(1);
    let resp_down = first_u32(v, &["ResponseTimeDown", "ResponseDownTicks"]).unwrap_or(resp_up).max(1);
    let ignore_at_limits = first_bool(v, &["IgnoreHysteresisAtLimits", "IgnoreAtLimits"]).unwrap_or(true);
    HysteresisConfig {
        up_c: up,
        down_c: down,
        response_up_ticks: resp_up,
        response_down_ticks: resp_down,
        ignore_at_limits,
    }
}

fn parse_curve_points(v: &Value) -> Vec<CurvePoint> {
    let mut points = Vec::new();
    if let Some(arr) = v.get("Points").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                if let Ok(pt) = s.parse::<CurvePoint>() {
                    points.push(pt);
                }
            } else if let Some(obj) = item.as_object() {
                let t = obj
                    .get("Temperature")
                    .or_else(|| obj.get("X"))
                    .or_else(|| obj.get("temp"))
                    .and_then(Value::as_f64);
                let s = obj
                    .get("Value")
                    .or_else(|| obj.get("Y"))
                    .or_else(|| obj.get("speed"))
                    .and_then(Value::as_f64);
                if let (Some(t), Some(s)) = (t, s) {
                    points.push(CurvePoint::new(t as f32, s as f32));
                }
            }
        }
    }
    if points.len() < 2 {
        return GraphConfig::default().points;
    }
    points
}

fn parse_calibration_points(v: &Value) -> Vec<CalibrationPoint> {
    let mut out = Vec::new();
    let Some(arr) = v.get("Calibration").and_then(Value::as_array) else {
        return out;
    };
    for item in arr {
        let pct = first_u32(item, &["Key", "Percent", "percent"]);
        let rpm = first_u32(item, &["Value", "Rpm", "rpm"]);
        if let (Some(pct), Some(rpm)) = (pct, rpm) {
            let avoid = first_bool(item, &["Avoid", "avoid"]).unwrap_or(false);
            out.push(CalibrationPoint::new(pct.min(100) as u8, rpm.min(u16::MAX as u32) as u16, avoid));
        }
    }
    out
}

fn parse_mix_function(v: &Value) -> MixFunction {
    let key = first_str(v, &["SelectedMixFunction", "MixFunction", "Function"]);
    if let Some(s) = key {
        return match s.to_ascii_lowercase().as_str() {
            "min" => MixFunction::Min,
            "average" | "avg" => MixFunction::Average,
            "sum" => MixFunction::Sum,
            "subtract" | "sub" => MixFunction::Subtract,
            _ => MixFunction::Max,
        };
    }
    match first_u32(v, &["SelectedMixFunction", "MixFunction"]) {
        Some(1) => MixFunction::Min,
        Some(2) => MixFunction::Average,
        Some(3) => MixFunction::Sum,
        Some(4) => MixFunction::Subtract,
        _ => MixFunction::Max,
    }
}

fn first_str<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str))
}

fn first_f32(v: &Value, keys: &[&str]) -> Option<f32> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_f64).map(|x| x as f32))
}

fn first_u32(v: &Value, keys: &[&str]) -> Option<u32> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_u64).map(|x| x as u32))
}

fn first_bool(v: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_bool))
}

fn extract_sensor_id(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        let Some(val) = v.get(*k) else { continue };
        if let Some(s) = val.as_str()
            && !s.trim().is_empty()
        {
            return Some(s.trim().to_string());
        }
        if let Some(s) = first_str(val, &["Identifier", "Id", "Name"])
            && !s.trim().is_empty()
        {
            return Some(s.trim().to_string());
        }
    }
    None
}

fn extract_ref_name(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        let Some(val) = v.get(*k) else { continue };
        if let Some(s) = val.as_str()
            && !s.trim().is_empty()
        {
            return Some(s.trim().to_string());
        }
        if let Some(s) = first_str(val, &["Name"])
            && !s.trim().is_empty()
        {
            return Some(s.trim().to_string());
        }
    }
    None
}

fn extract_sensor_id_list(v: &Value, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for k in keys {
        let Some(arr) = v.get(*k).and_then(Value::as_array) else { continue };
        for item in arr {
            if let Some(s) = item.as_str()
                && !s.trim().is_empty()
            {
                out.push(s.trim().to_string());
            } else if let Some(s) = first_str(item, &["Identifier", "Id", "Name"])
                && !s.trim().is_empty()
            {
                out.push(s.trim().to_string());
            }
        }
    }
    out
}

fn extract_name_list(v: &Value, keys: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for k in keys {
        let Some(arr) = v.get(*k).and_then(Value::as_array) else { continue };
        for item in arr {
            if let Some(s) = item.as_str()
                && !s.trim().is_empty()
            {
                out.push(s.trim().to_string());
            } else if let Some(s) = first_str(item, &["Name"])
                && !s.trim().is_empty()
            {
                out.push(s.trim().to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_full_fancontrol_user_config_json() {
        let sample = r#"{
            "Main": {
                "CustomSensors": [
                    {
                        "$type": "FanControl.Domain.BackendProviders.CustomSensors.TimeAverageSensor, FanControl.Domain",
                        "Name": "CPU Smooth",
                        "SelectedTempSource": { "Identifier": "/amdcpu/0/temperature/2" },
                        "Time": 8
                    },
                    {
                        "$type": "FanControl.Domain.BackendProviders.CustomSensors.MixSensor, FanControl.Domain",
                        "Name": "Hot Max",
                        "SelectedMixFunction": "Max",
                        "SelectedTempSources": [
                            { "Identifier": "/amdcpu/0/temperature/2" },
                            { "Identifier": "/gpu-nvidia/0/temperature/0" }
                        ]
                    }
                ],
                "Curves": [
                    {
                        "$type": "FanControl.Domain.BackendProviders.FanCurves.GraphFanCurve, FanControl.Domain",
                        "Name": "CPU Graph",
                        "SelectedTempSource": { "Name": "CPU Smooth" },
                        "Points": ["40,25", "65,55", "85,100"],
                        "Hysteresis": 3.0,
                        "ResponseTime": 2
                    },
                    {
                        "$type": "FanControl.Domain.BackendProviders.FanCurves.LinearFanCurve, FanControl.Domain",
                        "Name": "GPU Linear",
                        "SelectedTempSource": { "Identifier": "/gpu-nvidia/0/temperature/0" },
                        "MinimumTemperature": 45.0,
                        "MaximumTemperature": 80.0,
                        "MinimumFanSpeed": 30.0,
                        "MaximumFanSpeed": 95.0
                    },
                    {
                        "$type": "FanControl.Domain.BackendProviders.FanCurves.MixFanCurve, FanControl.Domain",
                        "Name": "Case Mix",
                        "SelectedMixFunction": "Max",
                        "SelectedFanCurves": [{ "Name": "CPU Graph" }, { "Name": "GPU Linear" }]
                    },
                    {
                        "$type": "FanControl.Domain.BackendProviders.FanCurves.FlatFanCurve, FanControl.Domain",
                        "Name": "Pump Flat",
                        "Value": 75.0
                    }
                ],
                "Controls": [
                    {
                        "Identifier": "/lpc/nct6701d/0/control/0",
                        "NickName": "CPU Fan",
                        "Enable": true,
                        "SelectedFanCurve": { "Name": "CPU Graph" },
                        "PairedFanSensor": { "Identifier": "/lpc/nct6701d/0/fan/0" },
                        "SelectedStart": 20.0,
                        "SelectedStop": 10.0,
                        "StepUp": 6.0,
                        "StepDown": 4.0,
                        "ForceApply": true
                    }
                ],
                "Sensors": [
                    {
                        "Identifier": "/memory/dimm/1/temperature/1",
                        "IsHidden": true
                    },
                    {
                        "Identifier": "/lpc/nct6701d/0/temperature/1",
                        "NickName": "VRM",
                        "IsHidden": false
                    }
                ]
            }
        }"#;

        let report = import_fancontrol_json(sample).unwrap();
        assert!(report.warnings.is_empty(), "unexpected warnings: {:?}", report.warnings);
        assert_eq!(report.imported_custom_sensors, 2);
        assert_eq!(report.imported_curves, 4);
        assert_eq!(report.imported_controls, 1);
        assert_eq!(report.imported_overrides, 2);

        let ctrl = &report.config.controls[0];
        assert_eq!(ctrl.name, "CPU Fan");
        assert!(ctrl.enabled);
        assert_eq!(ctrl.curve.as_deref(), Some("CPU Graph"));
        assert_eq!(ctrl.paired_rpm.as_deref(), Some("/lpc/nct6701d/0/fan/0"));
        assert!(report.config.is_hidden("/memory/dimm/1/temperature/1"));
        assert_eq!(report.config.display_name("/lpc/nct6701d/0/temperature/1", "Temp #1"), "VRM");
    }
}
