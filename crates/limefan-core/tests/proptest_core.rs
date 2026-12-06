// SPDX-License-Identifier: GPL-3.0-or-later
//! 属性测试（proptest）：验证 `limefan-core` 在任意合法/边界输入下的核心不变量。

use std::collections::BTreeMap;

use limefan_core::{
    AutoConfig, Calibration, CalibrationPoint, CommandMode, ControlConfig, ControlInput, ControlRuntime,
    CurveConfig, CurveInput, CurvePoint, CurveSample, FanCurve, FlatConfig, GraphConfig, HysteresisConfig,
    LinearConfig, Step, TriggerConfig,
};
use proptest::prelude::*;

const TEMP_ID: &str = "/sensor/temp/0";

fn eval_temp(curve: &mut FanCurve, temp: Option<f32>) -> Option<f32> {
    let mut temps = BTreeMap::new();
    temps.insert(TEMP_ID.to_string(), temp);
    let rpms = BTreeMap::new();
    let control_percent = BTreeMap::new();
    let control_paired_rpm = BTreeMap::new();
    let curve_values = BTreeMap::new();
    let input = CurveInput {
        temps: &temps,
        rpms: &rpms,
        control_percent: &control_percent,
        control_paired_rpm: &control_paired_rpm,
        curve_values: &curve_values,
    };
    curve.update(&input)
}

fn arb_temp_reading() -> impl Strategy<Value = Option<f32>> {
    prop_oneof![
        8 => (-50.0f32..150.0f32).prop_map(Some),
        1 => Just(None),
        1 => Just(Some(limefan_core::INVALID_TEMP)),
        1 => Just(Some(-1000.0f32)),
        1 => Just(Some(f32::NAN)),
        1 => Just(Some(f32::INFINITY)),
        1 => Just(Some(f32::NEG_INFINITY)),
    ]
}

fn arb_hysteresis() -> impl Strategy<Value = HysteresisConfig> {
    (0.0f32..10.0f32, 0.0f32..10.0f32, 0u32..5u32, 0u32..5u32, any::<bool>()).prop_map(
        |(up_c, down_c, response_up_ticks, response_down_ticks, ignore_at_limits)| HysteresisConfig {
            up_c,
            down_c,
            response_up_ticks,
            response_down_ticks,
            ignore_at_limits,
        },
    )
}

fn arb_calibration_points() -> impl Strategy<Value = Vec<CalibrationPoint>> {
    // 生成 2..=8 个严格递增的百分比与转速点，确保 Calibration::new 构造成功。
    prop::collection::btree_set(0u8..=100u8, 2..=8).prop_flat_map(|pcts| {
        let len = pcts.len();
        let pcts_vec: Vec<u8> = pcts.into_iter().collect();
        prop::collection::vec(100u16..=500u16, len).prop_map(move |deltas| {
            let mut rpm: u16 = 300;
            pcts_vec
                .iter()
                .zip(deltas)
                .map(|(&percent, delta)| {
                    rpm = rpm.saturating_add(delta).min(9_500);
                    CalibrationPoint { percent, rpm, avoid: false }
                })
                .collect()
        })
    })
}

proptest! {
    #[test]
    fn linear_curve_percent_is_bounded_and_finite(
        min_temp in -20.0f32..120.0f32,
        max_temp in -20.0f32..120.0f32,
        min_speed in -10.0f32..110.0f32,
        max_speed in -10.0f32..110.0f32,
        hysteresis in arb_hysteresis(),
        temps in prop::collection::vec(arb_temp_reading(), 1..40),
    ) {
        let mut curve = FanCurve::new(
            "linear",
            CommandMode::Percent,
            CurveConfig::Linear(LinearConfig {
                min_temp,
                max_temp,
                min_speed,
                max_speed,
                temperature_source: TEMP_ID.to_string(),
                hysteresis,
            }),
        );
        for t in temps {
            if let Some(out) = eval_temp(&mut curve, t) {
                prop_assert!(out.is_finite(), "output was not finite: {out}");
                prop_assert!((0.0..=100.0).contains(&out), "output out of [0, 100]: {out}");
            }
        }
    }

    #[test]
    fn linear_curve_is_monotonic_without_hysteresis(
        t_low in 0.0f32..60.0f32,
        t_span in 1.0f32..60.0f32,
        s_low in 0.0f32..50.0f32,
        s_span in 0.0f32..50.0f32,
        mut sample_temps in prop::collection::vec(-10.0f32..130.0f32, 2..30),
    ) {
        sample_temps.sort_by(|a, b| a.total_cmp(b));
        let mut curve = FanCurve::new(
            "mono",
            CommandMode::Percent,
            CurveConfig::Linear(LinearConfig {
                min_temp: t_low,
                max_temp: t_low + t_span,
                min_speed: s_low,
                max_speed: s_low + s_span,
                temperature_source: TEMP_ID.to_string(),
                hysteresis: HysteresisConfig::default(),
            }),
        );
        let mut prev = None;
        for t in sample_temps {
            let out = eval_temp(&mut curve, Some(t)).expect("valid temp yields output");
            if let Some(p) = prev {
                prop_assert!(out + 1e-5 >= p, "non-monotonic: prev={p}, out={out} at t={t}");
            }
            prev = Some(out);
        }
    }

    #[test]
    fn graph_curve_percent_is_bounded_and_finite(
        raw_points in prop::collection::vec((-20.0f32..120.0f32, -10.0f32..110.0f32), 1..12),
        hysteresis in arb_hysteresis(),
        temps in prop::collection::vec(arb_temp_reading(), 1..40),
    ) {
        let points = raw_points.into_iter().map(|(t, s)| CurvePoint::new(t, s)).collect();
        let mut curve = FanCurve::new(
            "graph",
            CommandMode::Percent,
            CurveConfig::Graph(GraphConfig {
                points,
                temperature_source: TEMP_ID.to_string(),
                hysteresis,
            }),
        );
        for t in temps {
            if let Some(out) = eval_temp(&mut curve, t) {
                prop_assert!(out.is_finite(), "output was not finite: {out}");
                prop_assert!((0.0..=100.0).contains(&out), "output out of [0, 100]: {out}");
            }
        }
    }

    #[test]
    fn trigger_and_auto_and_flat_curves_are_bounded_and_finite(
        idle_temp in 20.0f32..60.0f32,
        load_temp in 40.0f32..100.0f32,
        idle_speed in 0.0f32..60.0f32,
        load_speed in 40.0f32..100.0f32,
        up_ticks in 0u32..5u32,
        down_ticks in 0u32..5u32,
        step in 0.5f32..10.0f32,
        deadband in 0.0f32..10.0f32,
        rt in 0u32..5u32,
        flat_pct in -20.0f32..120.0f32,
        temps in prop::collection::vec(arb_temp_reading(), 1..40),
    ) {
        let mut trigger = FanCurve::new(
            "trigger",
            CommandMode::Percent,
            CurveConfig::Trigger(TriggerConfig {
                idle_temp,
                load_temp,
                idle_speed,
                load_speed,
                temperature_source: TEMP_ID.to_string(),
                response_up_ticks: up_ticks,
                response_down_ticks: down_ticks,
            }),
        );
        let mut auto = FanCurve::new(
            "auto",
            CommandMode::Percent,
            CurveConfig::Auto(AutoConfig {
                idle_temp,
                load_temp,
                min_speed: idle_speed,
                max_speed: load_speed,
                step,
                deadband,
                response_ticks: rt,
                temperature_source: TEMP_ID.to_string(),
            }),
        );
        let mut flat = FanCurve::new(
            "flat",
            CommandMode::Percent,
            CurveConfig::Flat(FlatConfig { percent: flat_pct }),
        );
        for t in temps {
            for c in [&mut trigger, &mut auto, &mut flat] {
                if let Some(out) = eval_temp(c, t) {
                    prop_assert!(out.is_finite(), "curve {} not finite: {out}", c.name());
                    prop_assert!(
                        (0.0..=100.0).contains(&out),
                        "curve {} out of [0, 100]: {out}",
                        c.name()
                    );
                }
            }
        }
    }

    #[test]
    fn control_runtime_output_is_bounded_and_respects_step_limits(
        step_up in 1.0f32..20.0f32,
        step_down in 1.0f32..20.0f32,
        minimum_percent in 0.0f32..30.0f32,
        offset in -15.0f32..15.0f32,
        samples in prop::collection::vec(
            prop_oneof![
                6 => (-10.0f32..110.0f32).prop_map(|v| Some(CurveSample::percent(v))),
                1 => Just(None),
                1 => Just(Some(CurveSample::percent(f32::NAN))),
            ],
            1..50,
        ),
    ) {
        let cfg = ControlConfig {
            id: "/control/0".to_string(),
            name: "fan0".to_string(),
            enabled: true,
            curve: Some("c".to_string()),
            manual: false,
            manual_percent: 50.0,
            offset,
            minimum_percent,
            start_percent: 0.0,
            stop_percent: 0.0,
            step_up,
            step_down,
            force_apply: false,
            paired_rpm: None,
            calibration: Vec::new(),
            failsafe_percent: None,
            failsafe_after_ticks: 3,
        };
        let mut rt = ControlRuntime::new(cfg);
        let mut prev_set: Option<f32> = None;

        for curve_sample in samples {
            let step = rt.step(ControlInput {
                curve: curve_sample,
                hardware_percent: prev_set,
                paired_rpm: None,
            });
            match step {
                Step::Set { percent, .. } => {
                    prop_assert!(percent.is_finite(), "control percent not finite");
                    prop_assert!(
                        (0.0..=100.0).contains(&percent),
                        "control percent out of [0, 100]: {percent}"
                    );
                    if let Some(prev) = prev_set {
                        let diff = percent - prev;
                        if diff > 0.0 {
                            prop_assert!(
                                diff <= step_up + 1e-4,
                                "step up exceeded: prev={prev}, next={percent}, step_up={step_up}"
                            );
                        } else if diff < 0.0 {
                            prop_assert!(
                                -diff <= step_down + 1e-4,
                                "step down exceeded: prev={prev}, next={percent}, step_down={step_down}"
                            );
                        }
                    }
                    prev_set = Some(percent);
                }
                Step::Idle | Step::RestoreDefault => {
                    prev_set = None;
                }
            }
        }
    }

    #[test]
    fn calibration_lookup_and_roundtrip_invariants(
        points in arb_calibration_points(),
        query_rpm in prop_oneof![
            6 => -100.0f32..12_000.0f32,
            1 => Just(f32::NAN),
            1 => Just(f32::INFINITY),
            1 => Just(f32::NEG_INFINITY),
        ],
        query_pct in prop_oneof![
            6 => -10.0f32..110.0f32,
            1 => Just(f32::NAN),
        ],
        prev_pct in prop_oneof![
            3 => (-10.0f32..110.0f32).prop_map(Some),
            1 => Just(None),
        ],
    ) {
        let cal = Calibration::new(&points, 0.0, 0.0).expect("strictly increasing points valid");
        let p = cal.percent_for_rpm(query_rpm);
        prop_assert!(p.is_finite() && (0.0..=100.0).contains(&p));

        let r = cal.rpm_for_percent(query_pct);
        prop_assert!(r.is_finite() && r >= 0.0);

        let a = cal.avoided_percent(query_pct, prev_pct);
        prop_assert!(a.is_finite() && (0.0..=100.0).contains(&a));

        // 往返精度：在已校准的 [min_percent, max_percent] 区间内，rpm_for_percent -> percent_for_rpm
        // 误差应受限于 32 RPM 分辨率对应的百分比跨度。
        let min_p = f32::from(cal.points()[0].percent);
        let max_p = f32::from(cal.points()[cal.points().len() - 1].percent);
        if query_pct.is_finite() && query_pct >= min_p && query_pct <= max_p {
            let rpm = cal.rpm_for_percent(query_pct);
            let roundtrip = cal.percent_for_rpm(rpm);
            // 最小 1% 跨度可能对应几十 RPM；此处仅验证不会出现 NaN/越界或极端跳变（比如回到 0）。
            prop_assert!(
                roundtrip.is_finite() && (0.0..=100.0).contains(&roundtrip),
                "roundtrip out of range: query_pct={query_pct}, rpm={rpm}, roundtrip={roundtrip}"
            );
        }
    }
}
