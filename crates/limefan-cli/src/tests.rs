// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

#[test]
fn plain_number_targets_the_default_sensor() {
    let frames = parse_script("50\n60.5\n", "/cpu/temp");
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["/cpu/temp"], Some(50.0));
    assert_eq!(frames[1]["/cpu/temp"], Some(60.5));
}

#[test]
fn keyed_lines_accept_separators_and_missing() {
    let frames = parse_script("/a=1;/b=2\n/a=-; /b=3\n", "/default");
    assert_eq!(frames[0].len(), 2);
    assert_eq!(frames[1]["/a"], None);
    assert_eq!(frames[1]["/b"], Some(3.0));
}

#[test]
fn comments_and_blanks_are_skipped() {
    assert_eq!(parse_script("# c\n\n45\n", "/d").len(), 1);
}

#[test]
fn default_temperature_source_prefers_curve_source() {
    assert_eq!(default_temperature_source(&demo_config()), "/amdcpu/0/temperature/0");
}

#[test]
fn default_temperature_source_falls_back_to_custom_sensor() {
    let config = LimefanConfig {
        custom_sensors: vec![limefan_config::CustomSensorEntry::new(
            "avg",
            limefan_core::CustomSensorConfig::TimeAverage { sensor: "/x/temp".into(), window: 3 },
        )],
        ..Default::default()
    };
    assert_eq!(default_temperature_source(&config), "/x/temp");
}

#[test]
fn default_temperature_source_has_a_last_resort() {
    assert_eq!(default_temperature_source(&LimefanConfig::empty()), "/cpu/temperature/0");
}

fn control_info(id: &str, name: &str) -> limefan_engine::ControlInfo {
    limefan_engine::ControlInfo {
        id: id.into(),
        name: name.into(),
        origin: "测试硬件".into(),
        paired_rpm: None,
        supports_restore: true,
    }
}

#[test]
fn control_labels_prefer_names_and_never_collide() {
    let controls = vec![
        control_info("/gpu-nvidia/0/control/1", "GPU Fan"),
        control_info("/lpc/nct6701d/0/control/0", "Fan #1"),
        control_info("/lpc/nct6701d/0/control/1", "Fan #2"),
    ];
    assert_eq!(control_labels(&controls), vec!["GPU Fan", "Fan #1", "Fan #2"]);
}

#[test]
fn control_labels_disambiguate_duplicate_names() {
    // 真机上撞过的是 id 尾段（两个 ctl1），名字也可能撞
    let controls = vec![
        control_info("/a/control/0", "Fan"),
        control_info("/b/control/0", "Fan"),
        control_info("/c/control/0", ""),
    ];
    assert_eq!(control_labels(&controls), vec!["Fan", "Fan#2", "0"]);
}

#[test]
fn curve_inputs_only_lists_what_the_curves_read() {
    let config = LimefanConfig {
        curves: vec![
            limefan_config::CurveEntry::new(
                "CPU",
                limefan_core::CurveConfig::Graph(limefan_core::GraphConfig {
                    points: vec![
                        limefan_core::CurvePoint::new(40.0, 20.0),
                        limefan_core::CurvePoint::new(80.0, 100.0),
                    ],
                    temperature_source: "/amdcpu/0/temperature/2".into(),
                    ..Default::default()
                }),
            ),
            limefan_config::CurveEntry::new(
                "Case",
                limefan_core::CurveConfig::Mix(limefan_core::MixConfig {
                    function: limefan_core::MixFunction::Max,
                    curves: vec!["CPU".into()],
                }),
            ),
        ],
        ..Default::default()
    };
    let inputs = curve_inputs(&config);
    assert_eq!(inputs.len(), 1);
    assert!(inputs.contains("/amdcpu/0/temperature/2"));
    // 内存条的上限寄存器、未接的温度传感器都不该被算进来
    assert!(!inputs.contains("/memory/dimm/1/temperature/5"));
}

#[test]
fn readings_never_look_like_zero_when_they_are_missing() {
    assert_eq!(format_reading(None, "%.1 °C"), "读不到");
    assert_eq!(format_reading(Some(f32::NAN), "%.1 °C"), "读不到");
    assert_eq!(format_reading(Some(0.0), "%.0 rpm"), "0 rpm");
    assert_eq!(format_reading(Some(45.5), "%.1 °C"), "45.5 °C");
}

fn sensor(id: &str, name: &str, kind: limefan_core::SensorKind) -> limefan_engine::SensorInfo {
    limefan_engine::SensorInfo { id: id.into(), name: name.into(), origin: "测试硬件".into(), kind }
}

#[test]
fn adopt_prefers_the_cpu_package_temperature() {
    let sensors = vec![
        sensor("/lpc/nct6687d/temperature/0", "System", limefan_core::SensorKind::Temperature),
        sensor("/amdcpu/0/temperature/2", "Core (Tctl/Tdie)", limefan_core::SensorKind::Temperature),
        sensor("/gpu-nvidia/0/temperature/0", "GPU Core", limefan_core::SensorKind::Temperature),
    ];
    let picked = pick_temperature(&sensors, TemperatureRole::Cpu).unwrap();
    assert_eq!(picked.id, "/amdcpu/0/temperature/2");
}

#[test]
fn adopt_prefers_a_board_temperature_and_ignores_the_gpu() {
    let sensors = vec![
        sensor("/amdcpu/0/temperature/2", "Core (Tctl/Tdie)", limefan_core::SensorKind::Temperature),
        sensor("/lpc/nct6687d/temperature/1", "Motherboard", limefan_core::SensorKind::Temperature),
        sensor("/gpu-nvidia/0/temperature/0", "GPU Core", limefan_core::SensorKind::Temperature),
    ];
    let picked = pick_temperature(&sensors, TemperatureRole::Board).unwrap();
    assert_eq!(picked.id, "/lpc/nct6687d/temperature/1");
}

#[test]
fn adopt_ignores_non_temperature_sensors() {
    let sensors = vec![
        sensor("/lpc/nct6687d/fan/0", "CPU Fan", limefan_core::SensorKind::Rpm),
        sensor("/lpc/nct6687d/control/0", "CPU Fan", limefan_core::SensorKind::Control),
    ];
    assert!(pick_temperature(&sensors, TemperatureRole::Cpu).is_none());
    assert!(pick_temperature(&sensors, TemperatureRole::Board).is_none());
}

#[test]
fn adopt_returns_nothing_when_no_temperature_looks_like_the_role() {
    // 只有 GPU 温度：既不是 CPU 也不是主板
    let sensors =
        vec![sensor("/gpu-nvidia/0/temperature/0", "GPU Core", limefan_core::SensorKind::Temperature)];
    assert!(pick_temperature(&sensors, TemperatureRole::Cpu).is_none());
    assert!(pick_temperature(&sensors, TemperatureRole::Board).is_none());
}

#[test]
fn gpu_controls_are_recognised_by_id() {
    assert!(is_gpu_control("/gpu-nvidia/0/control/1"));
    assert!(is_gpu_control("/gpu-amd/0/control/0"));
    assert!(is_gpu_control("/gpu/0/control/0"));
    assert!(!is_gpu_control("/lpc/nct6701d/0/control/0"));
    assert!(!is_gpu_control("/lpc/it8688e/0/control/3"));
}

#[test]
fn adopt_picks_the_first_temperature_on_a_tie() {
    // 全是 /lpc/ 主板温度、名字都没有关键字 → 同分，应当取下标最小的那个
    let sensors = vec![
        sensor("/lpc/nct6701d/0/temperature/1", "Temperature #1", limefan_core::SensorKind::Temperature),
        sensor("/lpc/nct6701d/0/temperature/4", "Temperature #4", limefan_core::SensorKind::Temperature),
        sensor("/lpc/nct6701d/0/temperature/6", "Temperature #6", limefan_core::SensorKind::Temperature),
    ];
    let picked = pick_temperature(&sensors, TemperatureRole::Board).unwrap();
    assert_eq!(picked.id, "/lpc/nct6701d/0/temperature/1");
}

#[test]
fn truncate_keeps_short_strings_intact() {
    assert_eq!(truncate("短", 5), "短");
    assert_eq!(truncate("一二三四五", 5), "一二三四五");
    assert_eq!(truncate("一二三四五六", 5), "一二三四…");
}
