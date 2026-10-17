// SPDX-License-Identifier: GPL-3.0-or-later
//!
//! 校准任务与引擎的集成测试。
//!
//! 这一份测试要守住的核心主张只有一句：**校准一个控制点的时候，其它控制点
//! 照常按曲线工作**。这是把校准从 CLI 搬进引擎的全部理由 —— 以前 CLI 校准时，
//! 一台有 7 个风扇的机器上另外 6 个会一直停在 BIOS 最后设的占空比上。

use limefan_core::{
    CalibrationPhase, CommandMode, ControlConfig, CurveConfig, CurvePoint, GraphConfig, ScannerOptions,
};
use limefan_engine::{CalibrationResult, Engine, LimefanConfig, MockHardware};

const CALIBRATING: &str = "/lpc/test/control/0";
const OTHER: &str = "/lpc/test/control/1";

/// 温度 40 °C 时 graph 曲线给出 20%；两个风扇都低于 15% 不转。
fn setup() -> LimefanConfig {
    LimefanConfig {
        curves: vec![limefan_config::CurveEntry::new(
            "CPU",
            CurveConfig::Graph(GraphConfig {
                points: vec![CurvePoint::new(30.0, 10.0), CurvePoint::new(90.0, 90.0)],
                temperature_source: "/cpu/temp".into(),
                ..Default::default()
            }),
        )],
        controls: vec![
            ControlConfig {
                id: CALIBRATING.into(),
                name: "要校准的风扇".into(),
                enabled: true,
                curve: Some("CPU".into()),
                paired_rpm: Some("/lpc/test/fan/0".into()),
                ..Default::default()
            },
            ControlConfig {
                id: OTHER.into(),
                name: "另一个风扇".into(),
                enabled: true,
                curve: Some("CPU".into()),
                paired_rpm: Some("/lpc/test/fan/1".into()),
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

fn hardware() -> MockHardware {
    let mut hardware = MockHardware::new("校准集成测试");
    hardware.add_temperature("/cpu/temp", "CPU", 40.0);
    hardware.add_control(CALIBRATING, "要校准的风扇", Some("/lpc/test/fan/0"), 0.0, 1800.0);
    hardware.add_control(OTHER, "另一个风扇", Some("/lpc/test/fan/1"), 0.0, 1800.0);
    // 低于 15% 不转 —— 这样能走到"找启动点"那条路径
    for id in [CALIBRATING, OTHER] {
        hardware.set_fan_map(id, vec![(0.0, 0.0), (14.0, 0.0), (15.0, 180.0), (100.0, 1800.0)]);
    }
    hardware
}

fn fast() -> ScannerOptions {
    ScannerOptions {
        stabilize_count: 1,
        stabilize_window: 2,
        stabilize_tolerance: 40.0,
        max_value_ticks: 20,
        step_ticks: 10,
        fan_start_ticks: 2,
        ..Default::default()
    }
}

fn control<'a>(engine: &'a Engine, id: &str) -> &'a limefan_engine::ControlSnapshot {
    engine.snapshot().controls.iter().find(|control| control.id == id).expect("控制点存在")
}

#[test]
fn other_controls_keep_working_while_one_is_being_calibrated() {
    let mut engine = Engine::new(Box::new(hardware()), setup()).unwrap();

    // 先跑几 tick 让两个控制点都进入正常工作状态
    for _ in 0..3 {
        engine.tick();
    }
    let expected = control(&engine, OTHER).command.expect("另一个风扇在被控");
    assert!(control(&engine, OTHER).activated);

    engine.start_calibration(CALIBRATING, fast()).unwrap();

    // 一直跑到校准结束，全程断言"另一个风扇没被打断"
    let mut active_ticks = 0u32;
    let mut saw_descending = false;
    for _ in 0..500 {
        engine.tick();
        let Some(progress) = engine.snapshot().calibration else {
            break;
        };
        active_ticks += 1;
        if progress.phase == CalibrationPhase::Descending {
            saw_descending = true;
        }

        let other = control(&engine, OTHER);
        assert!(other.activated, "另一个风扇不该被校准打断");
        assert_eq!(other.command, Some(expected), "另一个风扇的指令应当仍然来自曲线");
        assert_eq!(other.curve.as_deref(), Some("CPU"));

        // 而被校准的那个由扫描器驱动
        let calibrating = control(&engine, CALIBRATING);
        assert!(calibrating.command.is_some(), "校准中的控制点应当有指令");
    }
    assert!(active_ticks > 10, "校准应当持续若干 tick，实际 {active_ticks}");
    assert!(saw_descending, "应当经过降速阶段");
}

#[test]
fn a_calibration_runs_to_completion_and_yields_a_table() {
    let mut engine = Engine::new(Box::new(hardware()), setup()).unwrap();
    engine.start_calibration(CALIBRATING, fast()).unwrap();

    let mut result = None;
    for _ in 0..500 {
        engine.tick();
        if let Some(finished) = engine.take_calibration_result() {
            result = Some(finished);
            break;
        }
    }

    let CalibrationResult::Done { control, outcome } = result.expect("校准应当完成") else {
        panic!("期望成功");
    };
    assert_eq!(control, CALIBRATING);
    assert!(outcome.is_usable(), "{outcome:?}");
    assert_eq!(outcome.max_rpm, 1800);
    assert_eq!(outcome.stop_percent, 16.0, "在 10% 观察到停转，+6");
    assert_eq!(outcome.start_percent, 22.0, "在 16% 转起来，+6");
    assert!(engine.snapshot().calibration.is_none(), "结束后快照里不该再有进度");
}

#[test]
fn the_control_resumes_from_the_hardware_reading_after_calibration() {
    let mut engine = Engine::new(Box::new(hardware()), setup()).unwrap();
    engine.start_calibration(CALIBRATING, fast()).unwrap();

    for _ in 0..500 {
        engine.tick();
        if engine.take_calibration_result().is_some() {
            break;
        }
    }

    // 校准结束的那一拍，这个控制点就已经重新由曲线接管了（校准步骤在控制循环之前）。
    let resumed = control(&engine, CALIBRATING);
    assert!(resumed.activated, "校准结束后应当重新激活");
    assert_eq!(resumed.curve.as_deref(), Some("CPU"));

    // 扫描器最后停在 70%，曲线的目标在 40 °C 时是 20% —— 所以第一拍只能走到
    // 70 - step_down(8) = 62%，证明它是从硬件读数（70%）而不是从 0 或旧值出发的。
    assert_eq!(resumed.command, Some(62.0), "应当从扫描器留下的 70% 出发再按步进限幅");

    // 下一拍继续按步进限幅往下走，而不是一步跳到曲线的 20%
    engine.tick();
    assert_eq!(control(&engine, CALIBRATING).command, Some(54.0));
}

#[test]
fn cancelling_stops_the_job_and_releases_the_control_point() {
    let mut engine = Engine::new(Box::new(hardware()), setup()).unwrap();
    engine.start_calibration(CALIBRATING, fast()).unwrap();
    for _ in 0..5 {
        engine.tick();
    }
    assert!(engine.snapshot().calibration.is_some());

    assert!(engine.cancel_calibration());
    match engine.take_calibration_result() {
        Some(CalibrationResult::Aborted { control, .. }) => assert_eq!(control, CALIBRATING),
        other => panic!("期望 Aborted，实际 {other:?}"),
    }

    // 取消之后控制点回到曲线控制
    engine.tick();
    assert!(control(&engine, CALIBRATING).activated);
    assert!(engine.snapshot().calibration.is_none());
    assert!(!engine.cancel_calibration(), "没有任务时返回 false");
}

#[test]
fn starting_a_calibration_on_an_unknown_control_is_an_error() {
    let mut engine = Engine::new(Box::new(hardware()), setup()).unwrap();
    let error = engine.start_calibration("/nope", fast()).unwrap_err();
    assert!(error.to_string().contains("/nope"), "{error}");
}

#[test]
fn starting_a_calibration_without_a_paired_sensor_is_an_error() {
    let mut config = setup();
    config.controls[0].paired_rpm = None;
    let mut engine = Engine::new(Box::new(hardware()), config).unwrap();
    let error = engine.start_calibration(CALIBRATING, fast()).unwrap_err();
    assert!(error.to_string().contains("转速传感器"), "{error}");
}

#[test]
fn only_one_calibration_at_a_time() {
    let mut engine = Engine::new(Box::new(hardware()), setup()).unwrap();
    engine.start_calibration(CALIBRATING, fast()).unwrap();
    let error = engine.start_calibration(OTHER, fast()).unwrap_err();
    assert!(error.to_string().contains("已经有一个"), "{error}");
}

#[test]
fn a_calibration_does_not_break_the_mode_of_other_curves() {
    // 另一个控制点用的是 RPM 模式 + 校准表，校准期间它不该受影响
    let mut config = setup();
    config.curves.push(limefan_config::CurveEntry {
        name: "固定".into(),
        mode: CommandMode::Percent,
        config: CurveConfig::Flat(limefan_core::FlatConfig { percent: 55.0 }),
    });
    config.controls[1].curve = Some("固定".into());

    let mut engine = Engine::new(Box::new(hardware()), config).unwrap();
    // 先让它从硬件读数（0%）爬到 55%（步进 8%/tick）
    for _ in 0..10 {
        engine.tick();
    }
    assert_eq!(control(&engine, OTHER).command, Some(55.0));

    engine.start_calibration(CALIBRATING, fast()).unwrap();
    for _ in 0..20 {
        engine.tick();
        assert_eq!(control(&engine, OTHER).command, Some(55.0), "定速曲线不该被校准影响");
    }
}
