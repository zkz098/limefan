// SPDX-License-Identifier: GPL-3.0-or-later
//! `view_model` 单元测试（从 `src/view_model.rs` 拆分以控制单文件行数）。

use limefan_config::LimefanConfig;
use limefan_ctl::StatusPayload;
use limefan_engine::{ControlSnapshot, Snapshot};
use limefan_ui::view_model::*;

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
        emergency_mode: false,
        active_rule: None,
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
        emergency_mode: false,
        active_rule: None,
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
    let points = vec![limefan_core::CurvePoint::new(40.0, 20.0), limefan_core::CurvePoint::new(80.0, 100.0)];
    let (low, high) = editor_range(&points);
    assert!(low < 40.0 && high > 80.0, "{low}..{high}");
    assert_eq!(low % 5.0, 0.0, "取整到 5 °C：{low}");
    // 跨度太小的时候放大到 20 °C，免得两点被拉成一条陡线
    let (low, high) =
        editor_range(&[limefan_core::CurvePoint::new(50.0, 20.0), limefan_core::CurvePoint::new(52.0, 60.0)]);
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
