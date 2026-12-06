// SPDX-License-Identifier: GPL-3.0-or-later
//! 属性测试（proptest）：验证 `limefan-config` 的 TOML 序列化/反序列化往返及
//! 任意输入下的健壮性（永不 panic）。

use limefan_config::{
    CurveEntry, FORMAT_VERSION, LimefanConfig, SensorOverride, parse, to_toml_string, validate_profile_name,
};
use limefan_core::{CommandMode, ControlConfig, CurveConfig, FlatConfig, HysteresisConfig, LinearConfig};
use proptest::prelude::*;

fn arb_name() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_-]{1,20}"
}

fn arb_curve_entry() -> impl Strategy<Value = CurveEntry> {
    (
        arb_name(),
        prop_oneof![Just(CommandMode::Percent), Just(CommandMode::Rpm)],
        prop_oneof![
            (20.0f32..50.0f32, 55.0f32..95.0f32, 0.0f32..40.0f32, 50.0f32..100.0f32).prop_map(
                |(min_temp, max_temp, min_speed, max_speed)| CurveConfig::Linear(LinearConfig {
                    min_temp,
                    max_temp,
                    min_speed,
                    max_speed,
                    temperature_source: "/sensor/temp/0".to_string(),
                    hysteresis: HysteresisConfig::default(),
                }),
            ),
            (0.0f32..100.0f32).prop_map(|percent| CurveConfig::Flat(FlatConfig { percent })),
        ],
    )
        .prop_map(|(name, mode, config)| CurveEntry { name, mode, config })
}

fn arb_control_config() -> impl Strategy<Value = ControlConfig> {
    (arb_name(), any::<bool>(), 0.0f32..100.0f32, 0.0f32..30.0f32).prop_map(
        |(name, enabled, manual_percent, minimum_percent)| ControlConfig {
            id: format!("/control/{name}"),
            name,
            enabled,
            curve: None,
            manual: false,
            manual_percent,
            offset: 0.0,
            minimum_percent,
            start_percent: 0.0,
            stop_percent: 0.0,
            step_up: 8.0,
            step_down: 8.0,
            force_apply: false,
            paired_rpm: None,
            calibration: Vec::new(),
            failsafe_percent: None,
            failsafe_after_ticks: 3,
        },
    )
}

proptest! {
    #[test]
    fn toml_roundtrip_preserves_generated_config(
        curves in prop::collection::vec(arb_curve_entry(), 0..5),
        controls in prop::collection::vec(arb_control_config(), 0..5),
        overrides in prop::collection::vec((arb_name(), prop::option::of(arb_name()), any::<bool>()), 0..4),
    ) {
        let sensor_overrides = overrides
            .into_iter()
            .map(|(id, name, hidden)| SensorOverride {
                id: format!("/sensor/{id}"),
                name,
                hidden,
            })
            .collect();
        let config = LimefanConfig {
            format_version: FORMAT_VERSION,
            curves,
            controls,
            custom_sensors: Vec::new(),
            sensor_overrides,
            safety: limefan_config::SafetyConfig::default(),
        };

        let toml_text = to_toml_string(&config).expect("serialize generated config");
        let parsed = parse(&toml_text).expect("parse serialized config");
        prop_assert_eq!(parsed, config);
    }

    #[test]
    fn parse_never_panics_on_arbitrary_strings(input in "\\PC{0,512}") {
        let _ = parse(&input);
    }

    #[test]
    fn validate_profile_name_never_panics(name in "\\PC{0,128}") {
        let _ = validate_profile_name(&name);
    }
}
