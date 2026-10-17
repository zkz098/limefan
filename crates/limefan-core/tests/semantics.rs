// SPDX-License-Identifier: GPL-3.0-or-later
//!
//! 控制语义的**金标准测试**。
//!
//! 这个文件的每一条断言都对应 `docs/control-semantics.md` 里的一个编号
//! （`C-xx`）。它是这个项目的功能规格被固化的地方：
//!
//! * 改行为必须先改规格，再改这里的断言，评审时能看到"语义变了"；
//! * 从别的风扇控制软件迁移过来的用户，其参数语义由这些用例保证；
//! * 因为我们是独立实现，规格是我们自己的表达，测试是我们自己的代码——
//!   没有任何反向工程产物进入这里。
//!
//! 运行：`cargo test -p limefan-core --test semantics -- --nocapture`

use limefan_core::{
    AutoConfig, CalibrationPoint, CommandMode, ControlConfig, ControlInput, ControlRuntime, CurveConfig,
    CurveInput, CurvePoint, CurveSample, FanCurve, GraphConfig, HysteresisConfig, LinearConfig, MixConfig,
    MixFunction, Step, TriggerConfig,
};
use std::collections::BTreeMap;

// ---------------------------------------------------------------- 测试脚手架

fn percent_input(target: Option<f32>, hardware: Option<f32>) -> ControlInput {
    ControlInput { curve: target.map(CurveSample::percent), hardware_percent: hardware, paired_rpm: None }
}

fn control() -> ControlRuntime {
    ControlRuntime::new(ControlConfig {
        id: "/test/control/0".into(),
        name: "test".into(),
        enabled: true,
        curve: Some("c".into()),
        ..Default::default()
    })
}

#[track_caller]
fn expect_set(step: Step) -> f32 {
    match step {
        Step::Set { percent, .. } => percent,
        other => panic!("期望 Step::Set，实际 {other:?}"),
    }
}

#[track_caller]
fn assert_close(actual: f32, expected: f32) {
    assert!((actual - expected).abs() < 1e-3, "期望 {expected}，实际 {actual}");
}

fn empty_input<'a>(
    temps: &'a BTreeMap<String, Option<f32>>,
    curves: &'a BTreeMap<String, f32>,
) -> CurveInput<'a> {
    CurveInput {
        temps,
        rpms: &EMPTY_F32,
        control_percent: &EMPTY_F32,
        control_paired_rpm: &EMPTY_PAIRED,
        curve_values: curves,
    }
}

static EMPTY_F32: std::sync::LazyLock<BTreeMap<String, Option<f32>>> =
    std::sync::LazyLock::new(BTreeMap::new);
static EMPTY_PAIRED: std::sync::LazyLock<BTreeMap<String, String>> = std::sync::LazyLock::new(BTreeMap::new);

fn graph_curve(points: &[(f32, f32)]) -> FanCurve {
    FanCurve::new(
        "c",
        CommandMode::Percent,
        CurveConfig::Graph(GraphConfig {
            points: points.iter().map(|(t, s)| CurvePoint::new(*t, *s)).collect(),
            temperature_source: "/test/temp/0".into(),
            hysteresis: HysteresisConfig::default(),
        }),
    )
}

fn temp(value: f32) -> BTreeMap<String, Option<f32>> {
    [("/test/temp/0".to_string(), Some(value))].into_iter().collect()
}

// ------------------------------------------------------------------ C-01..C-10

/// C-01：曲线没有可用输入时，控制**不激活**并且交还固件（而不是写 0%）。
#[test]
fn c01_missing_curve_restores_default() {
    let mut runtime = control();
    let active = runtime.step(percent_input(Some(50.0), Some(50.0)));
    assert!(runtime.is_activated(), "应当先激活：{active:?}");

    let step = runtime.step(percent_input(None, Some(50.0)));
    assert_eq!(step, Step::RestoreDefault, "失去输入必须交还固件");
    assert!(!runtime.is_activated());

    // 之后保持 Idle，不要每个 tick 都重复交还（避免刷硬件）
    assert_eq!(runtime.step(percent_input(None, Some(50.0))), Step::Idle);
}

/// C-02：首次运行以**硬件当前读数**为起点，避免从 0 猛冲。
#[test]
fn c02_first_command_starts_from_hardware_reading() {
    let mut runtime = control();
    let step = runtime.step(percent_input(Some(60.0), Some(42.0)));
    assert_close(expect_set(step), 42.0 + 8.0);
}

/// C-03 / C-04：每 tick 的变化量受 stepUp / stepDown 限制。
#[test]
fn c03_c04_stepping_is_rate_limited() {
    let mut runtime = control();
    assert_close(expect_set(runtime.step(percent_input(Some(30.0), Some(30.0)))), 30.0);
    assert_close(expect_set(runtime.step(percent_input(Some(60.0), Some(30.0)))), 38.0);
    assert_close(expect_set(runtime.step(percent_input(Some(0.0), Some(38.0)))), 30.0);
}

/// C-05：start% 是"起动脉冲"——连续输出 start%，之后回到正常步进。
#[test]
fn c05_kickstart_pulse() {
    let mut config = ControlConfig {
        id: "/test/control/0".into(),
        enabled: true,
        curve: Some("c".into()),
        start_percent: 40.0,
        stop_percent: 25.0,
        ..Default::default()
    };
    config.step_up = 8.0;
    let mut runtime = ControlRuntime::new(config);

    for _ in 1..=5 {
        assert_close(expect_set(runtime.step(percent_input(Some(50.0), Some(0.0)))), 40.0);
    }
    // 第 6 tick 开始走正常步进
    assert_close(expect_set(runtime.step(percent_input(Some(50.0), Some(40.0)))), 48.0);
}

/// C-06：目标值低于 stop% 时直接归零。
#[test]
fn c06_below_stop_snaps_to_zero() {
    let mut runtime = ControlRuntime::new(ControlConfig {
        id: "/test/control/0".into(),
        enabled: true,
        curve: Some("c".into()),
        start_percent: 40.0,
        stop_percent: 25.0,
        ..Default::default()
    });
    assert_close(expect_set(runtime.step(percent_input(Some(20.0), Some(30.0)))), 0.0);
}

/// C-07：start% 为 0 时停转阈值不生效——这是需要文档化的已知行为。
#[test]
fn c07_stop_without_start_is_inert() {
    let runtime = ControlRuntime::new(ControlConfig {
        id: "/test/control/0".into(),
        enabled: true,
        curve: Some("c".into()),
        start_percent: 0.0,
        stop_percent: 25.0,
        ..Default::default()
    });
    assert_close(runtime.config().stop_percent, 0.0);

    let mut runtime = runtime;
    assert_close(expect_set(runtime.step(percent_input(Some(10.0), Some(10.0)))), 10.0);
}

/// C-08：start% == stop% 时阈值退化成 `start% - 1`。
#[test]
fn c08_equal_start_and_stop() {
    let build = || {
        ControlRuntime::new(ControlConfig {
            id: "/test/control/0".into(),
            enabled: true,
            curve: Some("c".into()),
            start_percent: 40.0,
            stop_percent: 40.0,
            ..Default::default()
        })
    };
    assert_close(expect_set(build().step(percent_input(Some(50.0), Some(39.0)))), 40.0);
    assert_close(expect_set(build().step(percent_input(Some(38.0), Some(39.0)))), 0.0);
}

/// C-09 / C-10：offset 在 clamp 之前施加；minimum% 是硬下限。
#[test]
fn c09_c10_offset_then_clamp() {
    let mut runtime = ControlRuntime::new(ControlConfig {
        id: "/test/control/0".into(),
        enabled: true,
        curve: Some("c".into()),
        offset: 10.0,
        minimum_percent: 30.0,
        ..Default::default()
    });
    assert_close(expect_set(runtime.step(percent_input(Some(25.0), None))), 35.0);

    let mut floored = ControlRuntime::new(ControlConfig {
        id: "/test/control/1".into(),
        enabled: true,
        curve: Some("c".into()),
        minimum_percent: 30.0,
        ..Default::default()
    });
    assert_close(expect_set(floored.step(percent_input(Some(-20.0), None))), 30.0);
}

// ----------------------------------------------------------------- C-11..C-13

/// C-11 / C-12：迟滞死区内曲线输出保持不变。
#[test]
fn c11_c12_hysteresis_holds_output_inside_deadband() {
    let mut curve = FanCurve::new(
        "c",
        CommandMode::Percent,
        CurveConfig::Linear(LinearConfig {
            min_temp: 20.0,
            max_temp: 80.0,
            min_speed: 0.0,
            max_speed: 100.0,
            temperature_source: "/test/temp/0".into(),
            hysteresis: HysteresisConfig { up_c: 2.0, down_c: 2.0, ..Default::default() },
        }),
    );
    let curves = BTreeMap::new();
    assert_close(curve.update(&empty_input(&temp(50.0), &curves)).unwrap(), 50.0);
    // 升 1.5 °C：不动
    assert_close(curve.update(&empty_input(&temp(51.5), &curves)).unwrap(), 50.0);
    // 降 1.9 °C（相对上一次被接受的 50）：不动
    assert_close(curve.update(&empty_input(&temp(48.1), &curves)).unwrap(), 50.0);
}

/// C-13：温度越出曲线定义域时无视迟滞立即跟随（`ignoreAtLimits`）。
#[test]
fn c13_limits_bypass_hysteresis() {
    let mut curve = FanCurve::new(
        "c",
        CommandMode::Percent,
        CurveConfig::Graph(GraphConfig {
            points: vec![CurvePoint::new(40.0, 20.0), CurvePoint::new(80.0, 100.0)],
            temperature_source: "/test/temp/0".into(),
            ..Default::default()
        }),
    );
    let curves = BTreeMap::new();
    // (60-40)/(80-40) = 0.5 ⇒ 20 + 80*0.5 = 60
    assert_close(curve.update(&empty_input(&temp(60.0), &curves)).unwrap(), 60.0);
    // 越出曲线上界：立即给 100，不等迟滞
    assert_close(curve.update(&empty_input(&temp(85.0), &curves)).unwrap(), 100.0);
    // 再从 85 降到 81（仍在界外）
    assert_close(curve.update(&empty_input(&temp(81.0), &curves)).unwrap(), 100.0);
}

// ----------------------------------------------------------------- C-14..C-16

/// C-14：硬件读数与指令持续不符 → 判定为被外部程序覆盖。
#[test]
fn c14_external_override_detected() {
    let mut runtime = control();
    runtime.step(percent_input(Some(50.0), Some(50.0)));
    for tick in 1..10 {
        runtime.step(percent_input(Some(50.0), Some(91.0)));
        assert!(!runtime.external_override(), "第 {tick} 个 tick 不应判定");
    }
    runtime.step(percent_input(Some(50.0), Some(91.0)));
    assert!(runtime.external_override(), "连续 10 tick 后必须判定");
}

/// C-15：开启 forceApply 时立即抢回控制权，并要求一次真实写入。
#[test]
fn c15_force_apply_requests_real_write() {
    let mut runtime = ControlRuntime::new(ControlConfig {
        id: "/test/control/0".into(),
        enabled: true,
        curve: Some("c".into()),
        force_apply: true,
        ..Default::default()
    });
    runtime.step(percent_input(Some(50.0), Some(50.0)));
    let step = runtime.step(percent_input(Some(50.0), Some(91.0)));
    assert!(matches!(step, Step::Set { force: true, .. }), "实际 {step:?}");
}

/// C-16：RPM 模式但没有校准表 → 不激活（无法换算）。
#[test]
fn c16_rpm_mode_without_calibration_is_inactive() {
    let mut runtime = control();
    let step = runtime.step(ControlInput {
        curve: Some(CurveSample::rpm(900.0)),
        hardware_percent: Some(30.0),
        paired_rpm: None,
    });
    assert_eq!(step, Step::Idle);
}

// ----------------------------------------------------------------- C-17..C-19

fn calibrated_control() -> ControlRuntime {
    ControlRuntime::new(ControlConfig {
        id: "/test/control/0".into(),
        enabled: true,
        curve: Some("c".into()),
        calibration: vec![
            CalibrationPoint::new(20, 600, false),
            CalibrationPoint::new(80, 1600, false),
            CalibrationPoint::new(100, 2000, false),
        ],
        ..Default::default()
    })
}

/// C-17：RPM 模式用校准表把目标转速换算成百分比。
#[test]
fn c17_rpm_mode_uses_calibration_table() {
    let mut runtime = calibrated_control();
    let value = expect_set(runtime.step(ControlInput {
        curve: Some(CurveSample::rpm(1100.0)),
        hardware_percent: None,
        paired_rpm: None,
    }));
    // 600→20%, 1600→80% ⇒ 1100 rpm 约 50%
    assert!((value - 50.0).abs() < 2.0, "实际 {value}");
}

/// C-18 / C-19：校准避让区按"来向"决定推到哪一侧。
#[test]
fn c18_c19_avoid_region_is_directional() {
    let build = || {
        ControlRuntime::new(ControlConfig {
            id: "/test/control/0".into(),
            enabled: true,
            curve: Some("c".into()),
            calibration: vec![
                CalibrationPoint::new(20, 400, false),
                CalibrationPoint::new(40, 800, true),
                CalibrationPoint::new(60, 1200, true),
                CalibrationPoint::new(80, 1600, false),
            ],
            ..Default::default()
        })
    };

    // 从下往上：被推到区间下界 40（再受步进限幅从 39 走到 40）
    let mut rising = build();
    rising.step(percent_input(Some(39.0), Some(39.0)));
    assert_close(expect_set(rising.step(percent_input(Some(45.0), Some(39.0)))), 40.0);
    assert!(rising.in_avoid());

    // 从上往下：被推到区间上界 60
    let mut falling = build();
    falling.step(percent_input(Some(70.0), Some(70.0)));
    assert_close(expect_set(falling.step(percent_input(Some(45.0), Some(70.0)))), 62.0);
    assert!(falling.in_avoid());
}

// ----------------------------------------------------------------- C-20..C-25

fn auto_curve() -> FanCurve {
    FanCurve::new(
        "c",
        CommandMode::Percent,
        CurveConfig::Auto(AutoConfig {
            idle_temp: 35.0,
            load_temp: 70.0,
            min_speed: 50.0,
            max_speed: 80.0,
            step: 2.0,
            deadband: 3.0,
            response_ticks: 1,
            temperature_source: "/test/temp/0".into(),
        }),
    )
}

/// C-20：持续高于负载温度 → 保持在最大速度。
#[test]
fn c20_auto_stays_at_max_above_load_temp() {
    let mut curve = auto_curve();
    let curves = BTreeMap::new();
    assert_close(curve.update(&empty_input(&temp(78.0), &curves)).unwrap(), 80.0);
    for _ in 0..8 {
        assert_close(curve.update(&empty_input(&temp(78.0), &curves)).unwrap(), 80.0);
    }
}

/// C-21：负载区内的搜索以"区间中点"为目标，死区温度不再上探也不再下探。
///
/// 这条同时固化了一个容易误解的行为：`Auto` 在**首次**求值时会预先算出
/// `75% × (max-min) + min`（示例里是 72.5%）作为搜索起点，所以刚进入负载区
/// 时曲线会直接给出这个中点目标。真正写给硬件的值仍然受控制层的步进限幅约束。
#[test]
fn c21_auto_searches_around_midrange_target() {
    let mut curve = auto_curve();
    let curves = BTreeMap::new();
    curve.update(&empty_input(&temp(75.0), &curves));
    // 68 °C 落在 [loadTemp - deadband, loadTemp] = [67, 70] 内：
    // 既不满足升速条件，也不满足降速条件 → 输出搜索目标（区间中点）
    let mut last = 0.0;
    for _ in 0..8 {
        last = curve.update(&empty_input(&temp(68.0), &curves)).unwrap();
    }
    assert_close(last, 0.75 * (80.0 - 50.0) + 50.0);
}

/// C-22：Trigger 曲线是双稳态——回落到 idle 之前不会降速。
#[test]
fn c22_trigger_is_bistable() {
    let mut curve = FanCurve::new(
        "c",
        CommandMode::Percent,
        CurveConfig::Trigger(TriggerConfig {
            idle_temp: 35.0,
            load_temp: 70.0,
            idle_speed: 20.0,
            load_speed: 80.0,
            temperature_source: "/test/temp/0".into(),
            ..Default::default()
        }),
    );
    let curves = BTreeMap::new();
    assert_close(curve.update(&empty_input(&temp(60.0), &curves)).unwrap(), 20.0);
    assert_close(curve.update(&empty_input(&temp(72.0), &curves)).unwrap(), 80.0);
    // 回落但高于 idle：保持 80
    assert_close(curve.update(&empty_input(&temp(60.0), &curves)).unwrap(), 80.0);
    assert_close(curve.update(&empty_input(&temp(30.0), &curves)).unwrap(), 20.0);
}

/// C-23：Mix(Max) 跟随最热的那条曲线。
#[test]
fn c23_mix_max_follows_hottest() {
    let mut curve = FanCurve::new(
        "m",
        CommandMode::Percent,
        CurveConfig::Mix(MixConfig {
            function: MixFunction::Max,
            curves: vec!["a".into(), "b".into(), "c".into()],
        }),
    );
    let temps = BTreeMap::new();
    let mut values = BTreeMap::new();
    values.insert("a".to_string(), 20.0);
    values.insert("b".to_string(), 50.0);
    values.insert("c".to_string(), 30.0);
    assert_close(curve.update(&empty_input(&temps, &values)).unwrap(), 50.0);
}

/// C-24：Mix(Subtract) 是"第一条减去其余各条"。
#[test]
fn c24_mix_subtract() {
    let mut curve = FanCurve::new(
        "m",
        CommandMode::Percent,
        CurveConfig::Mix(MixConfig {
            function: MixFunction::Subtract,
            curves: vec!["a".into(), "b".into(), "c".into()],
        }),
    );
    let temps = BTreeMap::new();
    let mut values = BTreeMap::new();
    values.insert("a".to_string(), 50.0);
    values.insert("b".to_string(), 20.0);
    values.insert("c".to_string(), 10.0);
    assert_close(curve.update(&empty_input(&temps, &values)).unwrap(), 20.0);
}

/// C-25：图曲线的线性插值与区间外饱和。
#[test]
fn c25_graph_interpolation_and_saturation() {
    let mut curve = graph_curve(&[(20.0, 0.0), (60.0, 40.0), (80.0, 100.0)]);
    let curves = BTreeMap::new();
    assert_close(curve.update(&empty_input(&temp(40.0), &curves)).unwrap(), 20.0);
    assert_close(curve.update(&empty_input(&temp(70.0), &curves)).unwrap(), 70.0);
    assert_close(curve.update(&empty_input(&temp(10.0), &curves)).unwrap(), 0.0);
    assert_close(curve.update(&empty_input(&temp(95.0), &curves)).unwrap(), 100.0);
}

// ------------------------------------------------------- 不变量（属性式检查）

/// 无论输入怎样组合，控制层输出都必须是 0..=100 的有限值。
#[test]
fn invariant_output_always_in_range() {
    let mut runtime = calibrated_control();
    let samples = [
        None,
        Some(-1000.0),
        Some(0.0),
        Some(0.5),
        Some(50.0),
        Some(99.9),
        Some(100.0),
        Some(1000.0),
        Some(f32::NAN),
    ];
    for target in samples {
        for hardware in samples {
            for rpm in samples {
                let step = runtime.step(ControlInput {
                    curve: target.map(CurveSample::percent),
                    hardware_percent: hardware,
                    paired_rpm: rpm,
                });
                if let Step::Set { percent, .. } = step {
                    assert!(percent.is_finite(), "非有限输出 {percent}");
                    assert!((0.0..=100.0).contains(&percent), "越界输出 {percent}");
                }
            }
        }
    }
}
