// SPDX-License-Identifier: GPL-3.0-or-later
//! 引擎数据 → 界面模型。
//!
//! 全部是纯函数，所以"显示成什么样"这件事能被单测 —— 而它恰好是最容易出错、
//! 又最难在真机上看出问题的地方（"读不到"显示成 0、状态徽章的颜色不对、
//! 传感器排序乱跳）。
//!
//! 界面拿到的是**算好的字符串与颜色名**，它不做任何判断。这条分工与项目其它部分
//! 一致：逻辑在 Rust，`.slint` 只是视图。

use std::collections::{BTreeMap, BTreeSet};

use limefan_config::LimefanConfig;
use limefan_ctl::StatusPayload;
use limefan_engine::{ControlSnapshot, Snapshot};

use crate::ui::{ControlRow, CurveRow, Notice, SensorRow};

/// 读数缺省值：界面用**负数**表示"读不到"。
///
/// 为什么不直接用 `0`：`0%` 和 `0 rpm` 都是**合法读数**（风扇停转）。
/// 把它们和"读不到"混在一起，用户会以为风扇真的停了。
pub const MISSING: f32 = -1.0;

/// 格式化一个温度/转速读数。
///
/// 缺值显示"读不到"而不是 0 —— 这条在 CLI 里已经踩过一次（见
/// `docs/implementation-plan.md` 的坑 9）。
#[must_use]
pub fn format_reading(value: Option<f32>, unit: &str, decimals: usize) -> String {
    match value {
        Some(value) if value.is_finite() => {
            if decimals == 0 {
                format!("{value:.0} {unit}")
            } else {
                format!("{value:.decimals$} {unit}")
            }
        }
        _ => "读不到".to_string(),
    }
}

/// 一个控制点的状态徽章（文案 + 配色）。
///
/// 优先级刻意是"外部篡改 > 避让 > 未接管 > 手动 > 自动"：用户最需要先看到的是
/// "有别的东西在抢这个风扇"，而不是"这条曲线是自动的"。
#[must_use]
pub fn control_status(control: &ControlSnapshot) -> (&'static str, &'static str) {
    if control.external_override {
        ("被别的程序抢了", "warning")
    } else if control.in_avoid {
        ("在避让区", "warning")
    } else if control.enabled && !control.activated {
        ("已交还固件", "neutral")
    } else if control.manual {
        ("手动", "info")
    } else if control.enabled {
        ("自动", "success")
    } else {
        ("未启用", "neutral")
    }
}

/// 控制点列表。
///
/// `manual_percent` 取自**配置**而不是快照：快照里的 `command` 是"这一拍实际写出的
/// 值"（含步进限幅），而滑块要显示的是用户设的目标。用错会让滑块在拖动时自己回弹。
#[must_use]
pub fn control_rows(config: &LimefanConfig, snapshot: &Snapshot) -> Vec<ControlRow> {
    let mut rows: Vec<ControlRow> = snapshot
        .controls
        .iter()
        .map(|control| {
            let configured = config.controls.iter().find(|entry| entry.id == control.id);
            let (status_text, status_tone) = control_status(control);
            ControlRow {
                id: control.id.clone().into(),
                name: if control.name.is_empty() {
                    control.id.clone().into()
                } else {
                    control.name.clone().into()
                },
                curve: control.curve.clone().unwrap_or_default().into(),
                command: control.command.unwrap_or(MISSING),
                hardware: control.hardware_percent.unwrap_or(MISSING),
                rpm: control.rpm.unwrap_or(MISSING),
                enabled: control.enabled,
                manual: control.manual,
                manual_percent: configured.map_or(50.0, |entry| entry.manual_percent),
                external_override: control.external_override,
                in_avoid: control.in_avoid,
                activated: control.activated,
                status_text: status_text.into(),
                status_tone: status_tone.into(),
            }
        })
        .collect();
    // 启用的排在前面：用户关心的是"现在在控什么"
    rows.sort_by_key(|row| (!row.enabled, row.name.to_string()));
    rows
}

/// 传感器列表：温度、转速、控制点读数合成一张表。
///
/// 顺序刻意是"温度 → 转速 → 占空比"，而不是按 id 字典序 —— 用户找的是
/// "CPU 多少度"，不是"id 以 /a 开头的那些"。
#[must_use]
pub fn sensor_rows(
    snapshot: &Snapshot,
    config: &LimefanConfig,
    sensors: &[limefan_engine::SensorInfo],
) -> Vec<SensorRow> {
    let used: BTreeSet<&str> = curve_inputs(config);
    let name_of = |id: &str| -> String {
        sensors
            .iter()
            .find(|sensor| sensor.id == id)
            .map_or_else(|| id.to_string(), |sensor| sensor.name.clone())
    };
    let mut rows = Vec::new();
    for (id, value) in &snapshot.temps {
        rows.push(SensorRow {
            id: id.clone().into(),
            name: name_of(id).into(),
            value: format_reading(*value, "°C", 1).into(),
            kind: "temperature".into(),
            used: used.contains(id.as_str()),
        });
    }
    for (id, value) in &snapshot.rpms {
        rows.push(SensorRow {
            id: id.clone().into(),
            name: name_of(id).into(),
            value: format_reading(*value, "rpm", 0).into(),
            kind: "rpm".into(),
            used: false,
        });
    }
    for control in &snapshot.controls {
        rows.push(SensorRow {
            id: control.id.clone().into(),
            name: name_of(&control.id).into(),
            value: format_reading(control.hardware_percent, "%", 1).into(),
            kind: "control".into(),
            used: false,
        });
    }
    rows
}

/// 曲线用到了哪些传感器 id（高亮用）。
#[must_use]
pub fn curve_inputs(config: &LimefanConfig) -> BTreeSet<&str> {
    let mut used = BTreeSet::new();
    for curve in &config.curves {
        if let Some(source) = curve.config.temperature_source() {
            used.insert(source.as_str());
        }
    }
    for sensor in &config.custom_sensors {
        for source in sensor.config.sources() {
            used.insert(source);
        }
    }
    used
}

/// 曲线列表。
#[must_use]
pub fn curve_rows(config: &LimefanConfig, snapshot: &Snapshot) -> Vec<CurveRow> {
    config
        .curves
        .iter()
        .map(|curve| {
            let output = snapshot
                .curves
                .get(&curve.name)
                .copied()
                .flatten()
                .map_or("—".to_string(), |value| format!("{value:.0}%"));
            let kind = curve.config.kind();
            let mode = curve_mode_label(&curve.config);
            let source = curve_source_label(&curve.config);
            let mut row = CurveRow {
                name: curve.name.clone().into(),
                mode: mode.into(),
                kind: kind.into(),
                source: source.into(),
                output: output.into(),
                min_temp: 35.0,
                max_temp: 75.0,
                min_speed: 30.0,
                max_speed: 80.0,
                flat_speed: 50.0,
                sync_control: "".into(),
                sync_offset: 0.0,
                sync_proportional: false,
                auto_step: 2.0,
                auto_deadband: 3.0,
                mix_function: "max".into(),
                mix_curves: "".into(),
            };
            match &curve.config {
                limefan_core::CurveConfig::Linear(l) => {
                    row.min_temp = l.min_temp;
                    row.max_temp = l.max_temp;
                    row.min_speed = l.min_speed;
                    row.max_speed = l.max_speed;
                }
                limefan_core::CurveConfig::Flat(f) => {
                    row.flat_speed = f.percent;
                }
                limefan_core::CurveConfig::Sync(s) => {
                    row.sync_control = s.control.clone().into();
                    row.sync_offset = s.offset;
                    row.sync_proportional = s.proportional;
                }
                limefan_core::CurveConfig::Auto(a) => {
                    row.min_temp = a.idle_temp;
                    row.max_temp = a.load_temp;
                    row.min_speed = a.min_speed;
                    row.max_speed = a.max_speed;
                    row.auto_step = a.step;
                    row.auto_deadband = a.deadband;
                }
                limefan_core::CurveConfig::Trigger(t) => {
                    row.min_temp = t.idle_temp;
                    row.max_temp = t.load_temp;
                    row.min_speed = t.idle_speed;
                    row.max_speed = t.load_speed;
                }
                limefan_core::CurveConfig::Mix(m) => {
                    row.mix_function = m.function.label().into();
                    row.mix_curves = m.curves.join(", ").into();
                }
                limefan_core::CurveConfig::Graph(_) => {}
            }
            row
        })
        .collect()
}

/// 为各类曲线计算预览点集（支持图形、线性、定速、触发、自动）。
#[must_use]
pub fn curve_visual_points(config: &LimefanConfig, name: &str) -> Option<Vec<limefan_core::CurvePoint>> {
    let curve = config.curves.iter().find(|curve| curve.name == name)?;
    match &curve.config {
        limefan_core::CurveConfig::Graph(graph) => Some(graph.points.clone()),
        limefan_core::CurveConfig::Linear(linear) => Some(vec![
            limefan_core::CurvePoint::new(20.0, linear.min_speed),
            limefan_core::CurvePoint::new(linear.min_temp.clamp(20.0, 100.0), linear.min_speed),
            limefan_core::CurvePoint::new(linear.max_temp.clamp(20.0, 100.0), linear.max_speed),
            limefan_core::CurvePoint::new(100.0, linear.max_speed),
        ]),
        limefan_core::CurveConfig::Flat(flat) => Some(vec![
            limefan_core::CurvePoint::new(20.0, flat.percent),
            limefan_core::CurvePoint::new(100.0, flat.percent),
        ]),
        limefan_core::CurveConfig::Trigger(trigger) => Some(vec![
            limefan_core::CurvePoint::new(20.0, trigger.idle_speed),
            limefan_core::CurvePoint::new(trigger.load_temp.clamp(20.0, 100.0), trigger.idle_speed),
            limefan_core::CurvePoint::new(trigger.load_temp.clamp(20.0, 100.0), trigger.load_speed),
            limefan_core::CurvePoint::new(100.0, trigger.load_speed),
        ]),
        limefan_core::CurveConfig::Auto(auto) => Some(vec![
            limefan_core::CurvePoint::new(20.0, auto.min_speed),
            limefan_core::CurvePoint::new(auto.idle_temp.clamp(20.0, 100.0), auto.min_speed),
            limefan_core::CurvePoint::new(auto.load_temp.clamp(20.0, 100.0), auto.max_speed),
            limefan_core::CurvePoint::new(100.0, auto.max_speed),
        ]),
        _ => None,
    }
}

/// 创建带有默认参数的指定类型曲线。
#[must_use]
pub fn create_default_curve(name: &str, kind: &str, source: &str) -> Option<limefan_config::CurveEntry> {
    use limefan_core::*;
    let source_id = source.to_string();
    let config = match kind {
        "linear" => CurveConfig::Linear(LinearConfig {
            min_temp: 35.0,
            max_temp: 75.0,
            min_speed: 30.0,
            max_speed: 85.0,
            temperature_source: source_id,
            hysteresis: HysteresisConfig::default(),
        }),
        "graph" => CurveConfig::Graph(GraphConfig {
            points: vec![
                CurvePoint::new(30.0, 20.0),
                CurvePoint::new(50.0, 40.0),
                CurvePoint::new(70.0, 70.0),
                CurvePoint::new(85.0, 100.0),
            ],
            temperature_source: source_id,
            hysteresis: HysteresisConfig::default(),
        }),
        "flat" => CurveConfig::Flat(FlatConfig { percent: 50.0 }),
        "sync" => CurveConfig::Sync(SyncConfig { control: source_id, offset: 0.0, proportional: false }),
        "auto" => CurveConfig::Auto(AutoConfig {
            idle_temp: 40.0,
            load_temp: 70.0,
            min_speed: 30.0,
            max_speed: 100.0,
            step: 2.0,
            deadband: 3.0,
            response_ticks: 2,
            temperature_source: source_id,
        }),
        "trigger" => CurveConfig::Trigger(TriggerConfig {
            idle_temp: 45.0,
            load_temp: 65.0,
            idle_speed: 30.0,
            load_speed: 80.0,
            temperature_source: source_id,
            response_up_ticks: 1,
            response_down_ticks: 1,
        }),
        "mix" => CurveConfig::Mix(MixConfig { function: MixFunction::Max, curves: vec![] }),
        _ => return None,
    };
    Some(limefan_config::CurveEntry::new(name, config))
}

/// 曲线类型的中文名。
#[must_use]
pub fn curve_mode_label(config: &limefan_core::CurveConfig) -> &'static str {
    use limefan_core::CurveConfig;
    match config {
        CurveConfig::Graph(_) => "图形",
        CurveConfig::Linear(_) => "线性",
        CurveConfig::Mix(_) => "组合",
        CurveConfig::Sync(_) => "同步",
        CurveConfig::Trigger(_) => "触发",
        CurveConfig::Auto(_) => "自动",
        CurveConfig::Flat(_) => "定速",
    }
}

/// 曲线输入的显示名。
#[must_use]
pub fn curve_source_label(config: &limefan_core::CurveConfig) -> String {
    use limefan_core::CurveConfig;
    match config {
        CurveConfig::Graph(graph) => graph.temperature_source.clone(),
        CurveConfig::Linear(linear) => linear.temperature_source.clone(),
        CurveConfig::Mix(mix) => format!("{} 条曲线", mix.curves.len()),
        CurveConfig::Sync(sync) => sync.control.clone(),
        CurveConfig::Trigger(trigger) => trigger.temperature_source.clone(),
        CurveConfig::Auto(_) => "（自动）".to_string(),
        CurveConfig::Flat(flat) => format!("{}%", flat.percent),
    }
}

/// 后端的提示 → 界面上的提示条。
///
/// 后端提示（`status.warnings`）是用户**唯一**能知道"PawnIO 没装"的途径，
/// 所以它们必须在界面上看得见。分色：提到"未安装/不可用/失败"的是危险，
/// 其余是警告。
#[must_use]
pub fn notices(status: &StatusPayload) -> Vec<Notice> {
    status
        .warnings
        .iter()
        .map(|warning| Notice {
            text: warning.clone().into(),
            tone: if warning.contains("未安装")
                || warning.contains("不可用")
                || warning.contains("失败")
                || warning.contains("打不开")
            {
                "danger".into()
            } else if warning.contains("最近的问题") {
                "warning".into()
            } else {
                "info".into()
            },
        })
        .collect()
}

/// 顶栏那一行"引擎在跑吗"的文案。
#[must_use]
pub fn engine_summary(status: &StatusPayload) -> String {
    format!(
        "后端 {} · 版本 {} · 已跑 {} tick · 配置档 {}",
        status.backend,
        status.version,
        status.ticks,
        status.current_profile.as_deref().unwrap_or("（无）")
    )
}

/// 曲线点（真实单位）→ 归一化点。用于曲线编辑器。
#[must_use]
pub fn curve_points_normalized(
    points: &[limefan_core::CurvePoint],
    temp_min: f32,
    temp_max: f32,
) -> Vec<crate::ui::CurvePoint> {
    points
        .iter()
        .map(|point| {
            let norm = crate::curve_edit::normalize(&[crate::curve_path::from_real(
                point.temp,
                point.speed,
                temp_min,
                temp_max,
            )]);
            let norm = norm.first().copied().unwrap_or(crate::curve_path::NormPoint::new(0.0, 0.0));
            crate::ui::CurvePoint { x: norm.x, y: norm.y }
        })
        .collect()
}

/// 归一化点（编辑器内部用的坐标）→ 曲线点（真实单位）。
///
/// 与 [`curve_points_real`] 的区别只是输入类型：编辑器里存的是
/// [`crate::curve_path::NormPoint`]，而 Slint 模型里是 `CurvePoint`。
#[must_use]
pub fn norm_points_real(
    points: &[crate::curve_path::NormPoint],
    temp_min: f32,
    temp_max: f32,
) -> Vec<limefan_core::CurvePoint> {
    crate::curve_edit::normalize(points)
        .into_iter()
        .map(|point| {
            let (temperature, percent) = crate::curve_path::to_real(point, temp_min, temp_max);
            limefan_core::CurvePoint::new(temperature.round(), percent.round())
        })
        .collect()
}

/// 归一化点 → 曲线点（真实单位），并排序去重。保存时用。
#[must_use]
pub fn curve_points_real(
    points: &[crate::ui::CurvePoint],
    temp_min: f32,
    temp_max: f32,
) -> Vec<limefan_core::CurvePoint> {
    let normalized: Vec<crate::curve_path::NormPoint> =
        points.iter().map(|point| crate::curve_path::NormPoint::new(point.x, point.y)).collect();
    crate::curve_edit::normalize(&normalized)
        .into_iter()
        .map(|point| {
            let (temperature, percent) = crate::curve_path::to_real(point, temp_min, temp_max);
            limefan_core::CurvePoint::new(temperature.round(), percent.round())
        })
        .collect()
}

/// 曲线编辑器的横轴范围：跟着数据的实际跨度走，而不是写死 20..100。
///
/// 写死的问题是"CPU 温度常年 30-70"，曲线只占中间一小段，看着平；而
/// "GPU 能到 90"又会被截断。取"数据范围向外取整 + 上下留一点余量"。
#[must_use]
pub fn editor_range(points: &[limefan_core::CurvePoint]) -> (f32, f32) {
    if points.is_empty() {
        return (20.0, 100.0);
    }
    let min = points.iter().map(|point| point.temp).fold(f32::MAX, f32::min);
    let max = points.iter().map(|point| point.temp).fold(f32::MIN, f32::max);
    // 向外取整到 5 °C，再各留 5 °C 余量；至少 20 °C 跨度，免得两点靠太近时被放大成一条陡线
    let low = ((min - 5.0) / 5.0).floor() * 5.0;
    let high = ((max + 5.0) / 5.0).ceil() * 5.0;
    if high - low < 20.0 {
        let centre = (low + high) / 2.0;
        (centre - 10.0, centre + 10.0)
    } else {
        (low, high)
    }
}

/// 取一条曲线的点（只有图形曲线有可编辑的点）。
#[must_use]
pub fn graph_points(config: &LimefanConfig, name: &str) -> Option<Vec<limefan_core::CurvePoint>> {
    let curve = config.curves.iter().find(|curve| curve.name == name)?;
    match &curve.config {
        limefan_core::CurveConfig::Graph(graph) => Some(graph.points.clone()),
        _ => None,
    }
}

/// 把新的点写回配置（保存曲线时用）。
///
/// 返回 `false` = 这条曲线不是图形曲线（或者不存在），改不了。
pub fn set_graph_points(
    config: &mut LimefanConfig,
    name: &str,
    points: Vec<limefan_core::CurvePoint>,
) -> bool {
    let Some(curve) = config.curves.iter_mut().find(|curve| curve.name == name) else {
        return false;
    };
    match &mut curve.config {
        limefan_core::CurveConfig::Graph(graph) => {
            graph.points = points;
            true
        }
        _ => false,
    }
}

/// 把 `BTreeMap<SensorId, Option<f32>>` 转成界面要的字符串表（诊断用）。
#[must_use]
pub fn reading_map(values: &BTreeMap<String, Option<f32>>) -> Vec<(String, String)> {
    values.iter().map(|(id, value)| (id.clone(), format_reading(*value, "", 1))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use limefan_engine::{ControlSnapshot, Snapshot};

    fn snapshot_with(control: ControlSnapshot) -> Snapshot {
        Snapshot { seq: 7, controls: vec![control], ..Default::default() }
    }

    fn control(id: &str) -> ControlSnapshot {
        ControlSnapshot {
            id: id.into(),
            name: format!("风扇 {id}"),
            enabled: true,
            manual: false,
            command: Some(42.0),
            hardware_percent: Some(40.0),
            rpm: Some(1000.0),
            paired_rpm: None,
            curve: Some("CPU".into()),
            external_override: false,
            in_avoid: false,
            activated: true,
            calibration_valid: false,
        }
    }

    /// `0 rpm` 是**合法读数**（风扇停转），"读不到"是另一回事 —— 混在一起
    /// 用户会以为风扇真的停了。
    #[test]
    fn missing_readings_never_look_like_zero() {
        assert_eq!(format_reading(None, "rpm", 0), "读不到");
        assert_eq!(format_reading(Some(f32::NAN), "°C", 1), "读不到");
        assert_eq!(format_reading(Some(0.0), "rpm", 0), "0 rpm");
        assert_eq!(format_reading(Some(45.5), "°C", 1), "45.5 °C");
    }

    #[test]
    fn the_status_badge_prioritises_external_override() {
        let mut control = control("/a");
        control.external_override = true;
        assert_eq!(control_status(&control).0, "被别的程序抢了");
        // 即使它同时是手动模式，也要先说"被抢了"
        control.manual = true;
        assert_eq!(control_status(&control).0, "被别的程序抢了");
        assert_eq!(control_status(&control).1, "warning");
    }

    #[test]
    fn the_status_badge_covers_every_state() {
        let mut control = control("/a");
        assert_eq!(control_status(&control), ("自动", "success"));
        control.manual = true;
        assert_eq!(control_status(&control), ("手动", "info"));
        control.manual = false;
        control.activated = false;
        assert_eq!(control_status(&control), ("已交还固件", "neutral"));
        control.enabled = false;
        assert_eq!(control_status(&control), ("未启用", "neutral"));
        control.enabled = true;
        control.activated = true;
        control.in_avoid = true;
        assert_eq!(control_status(&control), ("在避让区", "warning"));
    }

    #[test]
    fn missing_values_become_negative_so_the_ui_can_tell_them_apart() {
        let mut control = control("/a");
        control.command = None;
        control.rpm = None;
        let rows = control_rows(&LimefanConfig::empty(), &snapshot_with(control));
        assert_eq!(rows[0].command, MISSING);
        assert_eq!(rows[0].rpm, MISSING);
        assert_eq!(rows[0].hardware, 40.0);
    }

    /// 滑块显示的是**用户设的目标**（配置里的 `manual_percent`），不是这一拍
    /// 实际写出的值 —— 后者含步进限幅，用错会让滑块在拖动时自己回弹。
    #[test]
    fn the_manual_slider_reads_the_target_not_the_current_command() {
        let mut config = limefan_engine::demo_config();
        let id = config.controls[0].id.clone();
        config.controls[0].manual_percent = 80.0;

        let mut control = control(&id);
        control.manual = true;
        control.command = Some(48.0); // 还在往上爬
        let rows = control_rows(&config, &snapshot_with(control));
        assert_eq!(rows[0].manual_percent, 80.0, "滑块应当是目标值");
        assert_eq!(rows[0].command, 48.0, "指令列显示的是实际写出的值");
    }

    #[test]
    fn enabled_controls_sort_first() {
        let mut config = LimefanConfig::empty();
        config.controls.clear();
        let mut disabled = control("/b");
        disabled.enabled = false;
        let snapshot = Snapshot { seq: 1, controls: vec![disabled, control("/a")], ..Default::default() };
        let rows = control_rows(&config, &snapshot);
        assert!(rows[0].enabled, "启用的应当排在前面");
    }

    #[test]
    fn sensors_are_grouped_by_kind_not_by_id() {
        let mut snapshot = Snapshot::default();
        snapshot.temps.insert("/z/temperature".into(), Some(45.0));
        snapshot.rpms.insert("/a/fan".into(), Some(1000.0));
        let mut control = control("/m/control");
        control.hardware_percent = Some(50.0);
        snapshot.controls.push(control);
        let rows = sensor_rows(&snapshot, &LimefanConfig::empty(), &[]);
        let kinds: Vec<&str> = rows.iter().map(|row| row.kind.as_str()).collect();
        assert_eq!(kinds, vec!["temperature", "rpm", "control"]);
    }

    /// 曲线用到的传感器要高亮 —— 用户一眼就能看出"这条曲线读的是哪个温度"。
    #[test]
    fn sensors_used_by_curves_are_marked() {
        let config = limefan_engine::demo_config();
        let used = curve_inputs(&config);
        assert!(used.contains("/amdcpu/0/temperature/0"), "{used:?}");

        let mut snapshot = Snapshot::default();
        snapshot.temps.insert("/amdcpu/0/temperature/0".into(), Some(45.0));
        snapshot.temps.insert("/other/temperature".into(), Some(30.0));
        let rows = sensor_rows(&snapshot, &config, &[]);
        let cpu = rows.iter().find(|row| row.id == "/amdcpu/0/temperature/0").unwrap();
        let other = rows.iter().find(|row| row.id == "/other/temperature").unwrap();
        assert!(cpu.used && !other.used);
    }

    #[test]
    fn curve_rows_report_the_current_output() {
        let config = limefan_engine::demo_config();
        let mut snapshot = Snapshot::default();
        snapshot.curves.insert("CPU".into(), Some(42.0));
        let rows = curve_rows(&config, &snapshot);
        let cpu = rows.iter().find(|row| row.name == "CPU").unwrap();
        assert_eq!(cpu.output, "42%");
        assert_eq!(cpu.mode, "图形");
        // 没算过的曲线显示"—"而不是 0%
        let other = rows.iter().find(|row| row.name != "CPU").unwrap();
        assert_eq!(other.output, "—");
    }

    /// 后端提示是用户**唯一**能知道"PawnIO 没装"的途径 —— 必须分色且都在。
    #[test]
    fn notices_carry_every_warning_and_pick_a_tone() {
        let status = StatusPayload {
            version: "0.1.0".into(),
            ticks: 10,
            uptime_seconds: 10,
            backend: "PawnIO (纯 Rust)".into(),
            warnings: vec![
                "PawnIO 未安装".into(),
                "最近的问题：硬件采样失败".into(),
                "运行时基址只从备用地址对 0x64 读到".into(),
            ],
            control_count: 7,
            enabled_controls: 7,
            calibration: None,
            current_profile: Some("default".into()),
        };
        let notices = notices(&status);
        assert_eq!(notices.len(), 3, "一条都不能丢");
        assert_eq!(notices[0].tone, "danger", "没装驱动是危险");
        // "失败"比"最近的问题"更严重，所以是 danger —— 顺序是有意的
        assert_eq!(notices[1].tone, "danger");
        assert_eq!(notices[2].tone, "info");
    }

    #[test]
    fn the_engine_summary_mentions_the_backend_and_ticks() {
        let status = StatusPayload {
            version: "0.1.0".into(),
            ticks: 123,
            uptime_seconds: 123,
            backend: "mock".into(),
            warnings: vec![],
            control_count: 2,
            enabled_controls: 2,
            calibration: None,
            current_profile: None,
        };
        let text = engine_summary(&status);
        assert!(text.contains("mock"), "{text}");
        assert!(text.contains("123"), "{text}");
        assert!(text.contains("（无）"), "没有配置档要说清：{text}");
    }

    /// 横轴范围跟着数据走：写死 20..100 会让"CPU 常年 30-70"看着平，
    /// 又会把"GPU 到 90"截断。
    #[test]
    fn the_editor_range_follows_the_data_with_margin() {
        let points =
            vec![limefan_core::CurvePoint::new(40.0, 20.0), limefan_core::CurvePoint::new(80.0, 100.0)];
        let (low, high) = editor_range(&points);
        assert!(low < 40.0 && high > 80.0, "{low}..{high}");
        assert_eq!(low % 5.0, 0.0, "取整到 5 °C：{low}");
        // 跨度太小的时候放大到 20 °C，免得两点被拉成一条陡线
        let (low, high) = editor_range(&[
            limefan_core::CurvePoint::new(50.0, 20.0),
            limefan_core::CurvePoint::new(52.0, 60.0),
        ]);
        assert!(high - low >= 20.0, "{low}..{high}");
        assert_eq!(editor_range(&[]), (20.0, 100.0));
    }

    #[test]
    fn graph_points_round_trip_through_the_editor_representation() {
        let mut config = limefan_engine::demo_config();
        let points = graph_points(&config, "CPU").expect("CPU 是图形曲线");
        assert!(points.len() >= 2);

        let (low, high) = editor_range(&points);
        let normalized = curve_points_normalized(&points, low, high);
        assert!(normalized.iter().all(|point| (0.0..=1.0).contains(&point.x)));

        let back = curve_points_real(&normalized, low, high);
        assert_eq!(back.len(), points.len(), "往返不该丢点");
        for (before, after) in points.iter().zip(back.iter()) {
            assert!((before.temp - after.temp).abs() <= 1.0, "{before:?} vs {after:?}");
            assert!((before.speed - after.speed).abs() <= 1.0, "{before:?} vs {after:?}");
        }

        // 写回去
        let new_points =
            vec![limefan_core::CurvePoint::new(50.0, 50.0), limefan_core::CurvePoint::new(80.0, 100.0)];
        assert!(set_graph_points(&mut config, "CPU", new_points.clone()));
        assert_eq!(graph_points(&config, "CPU").unwrap(), new_points);
        // 非图形曲线：编辑器显示不了它，改不了，而且都要如实返回 None/false
        assert!(graph_points(&config, "System").is_none(), "System 是线性曲线，没有点");
        assert!(!set_graph_points(&mut config, "System", vec![]));
        assert!(!set_graph_points(&mut config, "没有这条", vec![]));
    }

    #[test]
    fn create_default_curve_supports_all_types() {
        for kind in ["linear", "graph", "flat", "sync", "auto", "trigger", "mix"] {
            let entry = create_default_curve("test_curve", kind, "temp_src");
            assert!(entry.is_some(), "failed for kind: {kind}");
            let entry = entry.unwrap();
            assert_eq!(entry.name, "test_curve");
            assert_eq!(entry.config.kind(), kind);
        }
        assert!(create_default_curve("bad", "unknown_type", "").is_none());
    }

    #[test]
    fn curve_visual_points_generates_points_for_multiple_types() {
        let mut config = LimefanConfig::empty();
        config.curves.push(create_default_curve("linear1", "linear", "temp").unwrap());
        config.curves.push(create_default_curve("flat1", "flat", "temp").unwrap());
        config.curves.push(create_default_curve("auto1", "auto", "temp").unwrap());
        config.curves.push(create_default_curve("trigger1", "trigger", "temp").unwrap());
        config.curves.push(create_default_curve("graph1", "graph", "temp").unwrap());
        config.curves.push(create_default_curve("sync1", "sync", "fan").unwrap());

        assert!(curve_visual_points(&config, "linear1").is_some());
        assert!(curve_visual_points(&config, "flat1").is_some());
        assert!(curve_visual_points(&config, "auto1").is_some());
        assert!(curve_visual_points(&config, "trigger1").is_some());
        assert!(curve_visual_points(&config, "graph1").is_some());
        // sync 没有温度图预览点
        assert!(curve_visual_points(&config, "sync1").is_none());
    }
}
