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

use limefan_config::{AutoProfileRule, LimefanConfig, RuleTrigger};
use limefan_core::CustomSensorConfig;
use limefan_ctl::{ProfileDto, StatusPayload};
use limefan_engine::{ControlSnapshot, Snapshot};

use crate::ui::{
    AutoRuleRow, CalibrationBanner, ControlRow, CurveRow, CustomSensorRow, Notice, ProfileRow, SensorRow,
};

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
        let name = name_of(id);
        let suspect =
            limefan_config::classify_sensor_suspect(id, &name, limefan_core::SensorKind::Temperature, *value);
        rows.push(SensorRow {
            id: id.clone().into(),
            name: config.display_name(id, &name).into(),
            value: format_reading(*value, "°C", 1).into(),
            kind: "temperature".into(),
            used: used.contains(id.as_str()),
            hidden: config.is_hidden(id),
            suspect: suspect.is_some(),
            suspect_reason: suspect.map_or("", limefan_config::SuspectReason::label).into(),
        });
    }
    for (id, value) in &snapshot.rpms {
        let name = name_of(id);
        let suspect =
            limefan_config::classify_sensor_suspect(id, &name, limefan_core::SensorKind::Rpm, *value);
        rows.push(SensorRow {
            id: id.clone().into(),
            name: config.display_name(id, &name).into(),
            value: format_reading(*value, "rpm", 0).into(),
            kind: "rpm".into(),
            used: false,
            hidden: config.is_hidden(id),
            suspect: suspect.is_some(),
            suspect_reason: suspect.map_or("", limefan_config::SuspectReason::label).into(),
        });
    }
    for control in &snapshot.controls {
        let name = name_of(&control.id);
        rows.push(SensorRow {
            id: control.id.clone().into(),
            name: config.display_name(&control.id, &name).into(),
            value: format_reading(control.hardware_percent, "%", 1).into(),
            kind: "control".into(),
            used: false,
            hidden: config.is_hidden(&control.id),
            suspect: false,
            suspect_reason: "".into(),
        });
    }
    rows
}

/// 统计被隐藏或自动识别为疑似无效的传感器数量。
#[must_use]
pub fn hidden_or_suspect_count(rows: &[SensorRow]) -> i32 {
    rows.iter().filter(|r| r.hidden || r.suspect).count() as i32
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

/// 校准进度横幅模型。
#[must_use]
pub fn calibration_banner(status: &StatusPayload) -> CalibrationBanner {
    match &status.calibration {
        Some(progress) => CalibrationBanner {
            active: true,
            control: format!("已耗时 {}s", progress.elapsed_ticks).into(),
            stage: format!("{:?}", progress.phase).into(),
            current_percent: progress.current_percent as i32,
            recorded_points: progress.points as i32,
        },
        None => CalibrationBanner {
            active: false,
            control: "".into(),
            stage: "".into(),
            current_percent: 0,
            recorded_points: 0,
        },
    }
}

/// 配置档列表模型。
#[must_use]
pub fn profile_rows(profiles: &[ProfileDto]) -> Vec<ProfileRow> {
    profiles
        .iter()
        .map(|p| ProfileRow {
            name: p.name.clone().into(),
            summary: format!(
                "{} 条曲线 · {} 个控制点 · {} 个自定义传感器",
                p.curves, p.controls, p.custom_sensors
            )
            .into(),
            current: p.current,
            error: p.error.clone().unwrap_or_default().into(),
        })
        .collect()
}

/// 按关键字过滤传感器（不区分大小写，匹配名称或 ID）。
#[must_use]
pub fn filter_sensor_rows(rows: Vec<SensorRow>, query: &str) -> Vec<SensorRow> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return rows;
    }
    rows.into_iter()
        .filter(|row| row.name.to_ascii_lowercase().contains(&q) || row.id.to_ascii_lowercase().contains(&q))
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

/// 自定义传感器列表。
#[must_use]
pub fn custom_sensor_rows(config: &LimefanConfig, snapshot: &Snapshot) -> Vec<CustomSensorRow> {
    config
        .custom_sensors
        .iter()
        .map(|entry| {
            let (kind_label, summary) = match &entry.config {
                CustomSensorConfig::Mix { function, sensors, .. } => {
                    (format!("混合 ({function:?})"), sensors.join(", "))
                }
                CustomSensorConfig::TimeAverage { sensor, window } => {
                    ("时间平均".to_string(), format!("{sensor}（窗口 {window} tick）"))
                }
                CustomSensorConfig::Offset { sensor, offset, proportional } => {
                    let unit = if *proportional { "%" } else { "°C" };
                    ("偏移补偿".to_string(), format!("{sensor} ({offset:+.1} {unit})"))
                }
                CustomSensorConfig::File { path } => ("外部文件".to_string(), path.display().to_string()),
            };
            let reading = snapshot.temps.get(&entry.name).copied().flatten();
            CustomSensorRow {
                name: entry.name.clone().into(),
                kind: entry.config.kind().into(),
                kind_label: kind_label.into(),
                summary: summary.into(),
                value: format_reading(reading, "°C", 1).into(),
            }
        })
        .collect()
}

/// 场景联动规则列表。
#[must_use]
pub fn auto_rule_rows(rules: &[AutoProfileRule], active_rule: Option<&str>) -> Vec<AutoRuleRow> {
    rules
        .iter()
        .map(|rule| {
            let (trigger_kind, trigger_summary) = match &rule.trigger {
                RuleTrigger::ProcessRunning { names } => {
                    ("process_running", format!("进程：{}", names.join(", ")))
                }
                RuleTrigger::PowerSource { on_ac } => {
                    ("power_source", if *on_ac { "电源：接通 AC".into() } else { "电源：使用电池".into() })
                }
                RuleTrigger::TimeWindow { start, end } => ("time_window", format!("时段：{start} – {end}")),
            };
            AutoRuleRow {
                name: rule.name.clone().into(),
                profile: rule.profile.clone().into(),
                enabled: rule.enabled,
                priority: rule.priority,
                debounce_seconds: rule.debounce_seconds as i32,
                trigger_kind: trigger_kind.into(),
                trigger_summary: trigger_summary.into(),
                active: active_rule == Some(rule.name.as_str()),
            }
        })
        .collect()
}

/// 把引擎快照里的异常告警转成横幅通知。
#[must_use]
pub fn alert_notices(snapshot: &Snapshot) -> Vec<Notice> {
    snapshot
        .alerts
        .iter()
        .map(|alert| Notice { text: alert.message.clone().into(), tone: "danger".into() })
        .collect()
}
