// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

fn temps(pairs: &[(&str, f32)]) -> BTreeMap<SensorId, Option<f32>> {
    pairs.iter().map(|(k, v)| ((*k).to_string(), Some(*v))).collect()
}

fn input<'a>(
    temps: &'a BTreeMap<SensorId, Option<f32>>,
    rpms: &'a BTreeMap<SensorId, Option<f32>>,
    controls: &'a BTreeMap<SensorId, Option<f32>>,
    paired: &'a BTreeMap<SensorId, SensorId>,
    curves: &'a BTreeMap<String, f32>,
) -> CurveInput<'a> {
    CurveInput { temps, rpms, control_percent: controls, control_paired_rpm: paired, curve_values: curves }
}

#[track_caller]
fn assert_close(actual: Option<f32>, expected: f32) {
    let actual = actual.expect("expected Some(_)");
    assert!((actual - expected).abs() < 1e-3, "expected {expected}, got {actual}");
}

fn graph(points: &[(f32, f32)], source: &str) -> FanCurve {
    FanCurve::new(
        "g",
        CommandMode::Percent,
        CurveConfig::Graph(GraphConfig {
            points: points.iter().map(|(t, s)| CurvePoint::new(*t, *s)).collect(),
            temperature_source: source.into(),
            ..Default::default()
        }),
    )
}

#[test]
fn graph_interpolates_and_saturates() {
    let (r, c, p, cv) = Default::default();
    let mut curve = graph(&[(20.0, 0.0), (80.0, 100.0)], "cpu");
    assert_close(curve.update(&input(&temps(&[("cpu", 50.0)]), &r, &c, &p, &cv)), 50.0);
    assert_close(curve.update(&input(&temps(&[("cpu", 10.0)]), &r, &c, &p, &cv)), 0.0);
    assert_close(curve.update(&input(&temps(&[("cpu", 90.0)]), &r, &c, &p, &cv)), 100.0);
}

#[test]
fn graph_sorts_points_by_temperature() {
    let (r, c, p, cv) = Default::default();
    let mut curve = graph(&[(80.0, 100.0), (20.0, 0.0), (50.0, 25.0)], "cpu");
    assert_close(curve.update(&input(&temps(&[("cpu", 65.0)]), &r, &c, &p, &cv)), 62.5);
}

#[test]
fn graph_without_temperature_returns_none_and_resets() {
    let (r, c, p, cv) = Default::default();
    let mut curve = graph(&[(20.0, 0.0), (80.0, 100.0)], "cpu");
    assert_close(curve.update(&input(&temps(&[("cpu", 50.0)]), &r, &c, &p, &cv)), 50.0);
    let empty = BTreeMap::new();
    assert_eq!(curve.update(&input(&empty, &r, &c, &p, &cv)), None);
    assert_eq!(curve.last(), None);
    // 恢复后重新从"首次求值"开始
    assert_close(curve.update(&input(&temps(&[("cpu", 60.0)]), &r, &c, &p, &cv)), 66.666_664);
}

#[test]
fn invalid_sentinel_is_treated_as_missing() {
    let (r, c, p, cv) = Default::default();
    let mut bad = BTreeMap::new();
    bad.insert("cpu".to_string(), Some(INVALID_TEMP));
    let mut curve = graph(&[(20.0, 0.0), (80.0, 100.0)], "cpu");
    assert_eq!(curve.update(&input(&bad, &r, &c, &p, &cv)), None);
}

#[test]
fn linear_is_linear_and_saturates() {
    let (r, c, p, cv) = Default::default();
    let mut curve = FanCurve::new(
        "l",
        CommandMode::Percent,
        CurveConfig::Linear(LinearConfig {
            min_temp: 20.0,
            max_temp: 80.0,
            min_speed: 0.0,
            max_speed: 100.0,
            temperature_source: "cpu".into(),
            hysteresis: HysteresisConfig::disabled(),
        }),
    );
    assert_close(curve.update(&input(&temps(&[("cpu", 50.0)]), &r, &c, &p, &cv)), 50.0);
    assert_close(curve.update(&input(&temps(&[("cpu", 5.0)]), &r, &c, &p, &cv)), 0.0);
    assert_close(curve.update(&input(&temps(&[("cpu", 100.0)]), &r, &c, &p, &cv)), 100.0);
}

#[test]
fn linear_hysteresis_holds_output() {
    let (r, c, p, cv) = Default::default();
    let mut curve = FanCurve::new(
        "l",
        CommandMode::Percent,
        CurveConfig::Linear(LinearConfig {
            min_temp: 20.0,
            max_temp: 80.0,
            min_speed: 0.0,
            max_speed: 100.0,
            temperature_source: "cpu".into(),
            hysteresis: HysteresisConfig { up_c: 4.0, down_c: 4.0, ..Default::default() },
        }),
    );
    assert_close(curve.update(&input(&temps(&[("cpu", 50.0)]), &r, &c, &p, &cv)), 50.0);
    assert_close(curve.update(&input(&temps(&[("cpu", 51.0)]), &r, &c, &p, &cv)), 50.0);
    assert_close(curve.update(&input(&temps(&[("cpu", 55.0)]), &r, &c, &p, &cv)), 58.333_33);
}

#[test]
fn trigger_is_bistable() {
    let (r, c, p, cv) = Default::default();
    let mut curve = FanCurve::new(
        "t",
        CommandMode::Percent,
        CurveConfig::Trigger(TriggerConfig {
            idle_temp: 35.0,
            load_temp: 70.0,
            idle_speed: 20.0,
            load_speed: 80.0,
            temperature_source: "cpu".into(),
            ..Default::default()
        }),
    );
    assert_close(curve.update(&input(&temps(&[("cpu", 60.0)]), &r, &c, &p, &cv)), 20.0);
    assert_close(curve.update(&input(&temps(&[("cpu", 72.0)]), &r, &c, &p, &cv)), 80.0);
    // 回落到 load 之下但仍高于 idle：保持 80
    assert_close(curve.update(&input(&temps(&[("cpu", 60.0)]), &r, &c, &p, &cv)), 80.0);
    assert_close(curve.update(&input(&temps(&[("cpu", 30.0)]), &r, &c, &p, &cv)), 20.0);
}

#[test]
fn trigger_respects_response_time() {
    let (r, c, p, cv) = Default::default();
    let mut curve = FanCurve::new(
        "t",
        CommandMode::Percent,
        CurveConfig::Trigger(TriggerConfig {
            idle_temp: 35.0,
            load_temp: 70.0,
            idle_speed: 20.0,
            load_speed: 80.0,
            temperature_source: "cpu".into(),
            response_up_ticks: 3,
            response_down_ticks: 1,
        }),
    );
    let cold = temps(&[("cpu", 40.0)]);
    let hot = temps(&[("cpu", 75.0)]);
    assert_close(curve.update(&input(&cold, &r, &c, &p, &cv)), 20.0);
    assert_close(curve.update(&input(&hot, &r, &c, &p, &cv)), 20.0);
    assert_close(curve.update(&input(&hot, &r, &c, &p, &cv)), 20.0);
    assert_close(curve.update(&input(&hot, &r, &c, &p, &cv)), 80.0);
}

#[test]
fn mix_all_functions() {
    let (t, r, c, p) = Default::default();
    let mut values = BTreeMap::new();
    values.insert("a".to_string(), 20.0);
    values.insert("b".to_string(), 50.0);
    values.insert("c".to_string(), 30.0);
    let inp = input(&t, &r, &c, &p, &values);

    let make = |f: MixFunction| {
        FanCurve::new(
            "m",
            CommandMode::Percent,
            CurveConfig::Mix(MixConfig { function: f, curves: vec!["a".into(), "b".into(), "c".into()] }),
        )
    };
    assert_close(make(MixFunction::Max).update(&inp), 50.0);
    assert_close(make(MixFunction::Min).update(&inp), 20.0);
    assert_close(make(MixFunction::Average).update(&inp), 33.333_33);
    assert_close(make(MixFunction::Sum).update(&inp), 100.0);
    assert_close(make(MixFunction::Subtract).update(&inp), -60.0);
}

#[test]
fn mix_sum_fails_when_any_input_missing() {
    let (t, r, c, p) = Default::default();
    let mut values = BTreeMap::new();
    values.insert("a".to_string(), 20.0);
    let inp = input(&t, &r, &c, &p, &values);
    let mut sum = FanCurve::new(
        "s",
        CommandMode::Percent,
        CurveConfig::Mix(MixConfig { function: MixFunction::Sum, curves: vec!["a".into(), "b".into()] }),
    );
    assert_eq!(sum.update(&inp), None);
    let mut max = FanCurve::new(
        "m",
        CommandMode::Percent,
        CurveConfig::Mix(MixConfig { function: MixFunction::Max, curves: vec!["a".into(), "b".into()] }),
    );
    assert_close(max.update(&inp), 20.0);
}

#[test]
fn mix_with_no_curves_is_none() {
    let (t, r, c, p, cv) = Default::default();
    let mut mix = FanCurve::new("m", CommandMode::Percent, CurveConfig::Mix(MixConfig::default()));
    assert_eq!(mix.update(&input(&t, &r, &c, &p, &cv)), None);
}

#[test]
fn sync_follows_control_with_offsets() {
    let (t, r) = Default::default();
    let mut controls = BTreeMap::new();
    controls.insert("sysfan".to_string(), Some(40.0));
    let p = BTreeMap::new();
    let cv = BTreeMap::new();
    let inp = input(&t, &r, &controls, &p, &cv);

    let mut abs = FanCurve::new(
        "s",
        CommandMode::Percent,
        CurveConfig::Sync(SyncConfig { control: "sysfan".into(), offset: 10.0, proportional: false }),
    );
    assert_close(abs.update(&inp), 50.0);

    let mut prop = FanCurve::new(
        "s",
        CommandMode::Percent,
        CurveConfig::Sync(SyncConfig { control: "sysfan".into(), offset: 50.0, proportional: true }),
    );
    assert_close(prop.update(&inp), 60.0);
}

fn auto_curve(min: f32, max: f32, response_ticks: u32) -> FanCurve {
    FanCurve::new(
        "a",
        CommandMode::Percent,
        CurveConfig::Auto(AutoConfig {
            idle_temp: 35.0,
            load_temp: 70.0,
            min_speed: min,
            max_speed: max,
            step: 2.0,
            deadband: 3.0,
            response_ticks,
            temperature_source: "cpu".into(),
        }),
    )
}

#[test]
fn auto_first_evaluation_lands_on_an_end() {
    let (r, c, p, cv) = Default::default();
    let mut hot = auto_curve(50.0, 80.0, 1);
    assert_close(hot.update(&input(&temps(&[("cpu", 75.0)]), &r, &c, &p, &cv)), 80.0);
    let mut cold = auto_curve(50.0, 80.0, 1);
    assert_close(cold.update(&input(&temps(&[("cpu", 40.0)]), &r, &c, &p, &cv)), 50.0);
}

#[test]
fn auto_backs_off_under_sustained_load_below_deadband() {
    let (r, c, p, cv) = Default::default();
    let mut curve = auto_curve(50.0, 80.0, 1);
    assert_close(curve.update(&input(&temps(&[("cpu", 75.0)]), &r, &c, &p, &cv)), 80.0);
    // 66 °C 在负载区（>= 59）但在死区下方（<= 67）且趋势平稳 → 逐步降速
    let warm = temps(&[("cpu", 66.0)]);
    let mut last = 80.0;
    for _ in 0..10 {
        last = curve.update(&input(&warm, &r, &c, &p, &cv)).unwrap();
    }
    assert!(last < 80.0, "应当开始降速，实际 {last}");
    assert!(last >= 50.0, "不得低于下限，实际 {last}");
}

#[test]
fn auto_steps_up_when_above_load_temperature() {
    let (r, c, p, cv) = Default::default();
    let mut curve = auto_curve(50.0, 90.0, 1);
    assert_close(curve.update(&input(&temps(&[("cpu", 75.0)]), &r, &c, &p, &cv)), 90.0);
    // 降到 71：仍在 load 之上 → 保持最大
    let warm = temps(&[("cpu", 71.0)]);
    let mut last = 0.0;
    for _ in 0..5 {
        last = curve.update(&input(&warm, &r, &c, &p, &cv)).unwrap();
    }
    assert_close(Some(last), 90.0);
}

#[test]
fn auto_never_exceeds_bounds() {
    let (r, c, p, cv) = Default::default();
    let mut curve = auto_curve(40.0, 60.0, 1);
    let hot = temps(&[("cpu", 95.0)]);
    for _ in 0..50 {
        let v = curve.update(&input(&hot, &r, &c, &p, &cv)).unwrap();
        assert!((0.0..=60.0).contains(&v), "越界输出 {v}");
    }
}

#[test]
fn auto_returns_to_idle_speed_when_cold() {
    let (r, c, p, cv) = Default::default();
    let mut curve = auto_curve(45.0, 80.0, 1);
    assert_close(curve.update(&input(&temps(&[("cpu", 75.0)]), &r, &c, &p, &cv)), 80.0);
    let cold = temps(&[("cpu", 30.0)]);
    let mut last = 0.0;
    for _ in 0..12 {
        last = curve.update(&input(&cold, &r, &c, &p, &cv)).unwrap();
    }
    assert_close(Some(last), 45.0);
}

#[test]
fn flat_curve_is_constant() {
    let (t, r, c, p, cv) = Default::default();
    let mut curve = FanCurve::new("f", CommandMode::Percent, CurveConfig::Flat(FlatConfig { percent: 37.0 }));
    for _ in 0..3 {
        assert_close(curve.update(&input(&t, &r, &c, &p, &cv)), 37.0);
    }
}

#[test]
fn rpm_mode_ceiling_is_applied() {
    let (t, r, c, p, cv) = Default::default();
    let mut curve = FanCurve::new("f", CommandMode::Rpm, CurveConfig::Flat(FlatConfig { percent: 50_000.0 }));
    assert_close(curve.update(&input(&t, &r, &c, &p, &cv)), 10_000.0);
}

#[test]
fn nan_flat_percent_becomes_zero() {
    let (t, r, c, p, cv) = Default::default();
    let mut curve =
        FanCurve::new("f", CommandMode::Percent, CurveConfig::Flat(FlatConfig { percent: f32::NAN }));
    assert_close(curve.update(&input(&t, &r, &c, &p, &cv)), 0.0);
}

#[test]
fn parse_curve_point() {
    assert_eq!("20,0".parse::<CurvePoint>().unwrap(), CurvePoint::new(20.0, 0.0));
    assert_eq!(" 80 , 100 ".parse::<CurvePoint>().unwrap(), CurvePoint::new(80.0, 100.0));
    assert!("nonsense".parse::<CurvePoint>().is_err());
    assert!("a,b".parse::<CurvePoint>().is_err());
}

#[test]
fn referenced_curves_only_for_mix() {
    assert!(CurveConfig::Flat(FlatConfig::default()).referenced_curves().is_empty());
    let mix = CurveConfig::Mix(MixConfig { function: MixFunction::Max, curves: vec!["a".into()] });
    assert_eq!(mix.referenced_curves(), ["a".to_string()]);
}
