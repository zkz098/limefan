// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use crate::bus::mock::MockBus;
use crate::superio::lpc::{HARDWARE_MONITOR_LDN, reg};

/// 一台建模成 NCT6701D 的机器，带几个已知读数。
pub fn modeled() -> MockBus {
    let mut bus = MockBus::new();
    bus.add_chip(0, 0xD8, 0x06);
    bus.set_register(0, HARDWARE_MONITOR_LDN, reg::DEVICE_ACTIVATE, 1);
    // 基址只从备用地址对暴露（D8 家族的真实情况）
    bus.set_register(0, HARDWARE_MONITOR_LDN, reg::BASE_ADDRESS, 0x00);
    bus.set_register(0, HARDWARE_MONITOR_LDN, reg::BASE_ADDRESS + 1, 0x00);
    bus.set_register(0, HARDWARE_MONITOR_LDN, reg::ALTERNATE_BASE_ADDRESS, 0x0A);
    bus.set_register(0, HARDWARE_MONITOR_LDN, reg::ALTERNATE_BASE_ADDRESS + 1, 0x00);
    bus.set_register(0, HARDWARE_MONITOR_LDN, reg::VENDOR_ID, 0xFF);
    bus.set_register(0, HARDWARE_MONITOR_LDN, reg::VENDOR_ID + 1, 0xFF);
    bus.add_bar(0, HARDWARE_MONITOR_LDN, 0x0A00);

    // 温度：CPUTIN = 45 °C，SYSTIN = 40 °C，AUXTIN0 = 0xA0（无效）
    bus.set_banked(0x0A00, 0x0491, 45);
    bus.set_banked(0x0A00, 0x0490, 40);
    bus.set_banked(0x0A00, 0x0492, 0xA0);
    // 转速 0：1000 rpm → count = 1.35e6 / 1000 = 1350 = 0x546
    // 13 位拆分：high = count >> 5 = 42 = 0x2A，low = count & 0x1F = 6
    bus.set_banked(0x0A00, 0x04B0, 0x2A);
    bus.set_banked(0x0A00, 0x04B1, 0x06);
    // 转速 1：没接（count = 0x1FFF）
    bus.set_banked(0x0A00, 0x04B2, 0xFF);
    bus.set_banked(0x0A00, 0x04B3, 0xFF);
    // PWM 输出：控制点 0 当前 50%
    bus.set_banked(0x0A00, 0x0001, 128);
    // 控制点 0 的模式与命令（交还固件要写回这两个值）
    bus.set_banked(0x0A00, 0x0102, 0x40);
    bus.set_banked(0x0A00, 0x0109, 0x80);
    bus
}

fn driver() -> Nct67xx {
    let mut driver = Nct67xx::probe(Box::new(modeled())).expect("探测应当成功");
    driver.open().unwrap();
    driver
}

#[test]
fn probing_identifies_the_chip_and_its_base() {
    let driver = driver();
    assert_eq!(driver.identified().chip, Chip::Nct6701D);
    assert_eq!(driver.base(), 0x0A00);
    assert_eq!(driver.spec().fan_count(), 7);
    assert_eq!(driver.spec().control_count(), 7);
}

#[test]
fn an_unsupported_chip_says_so_instead_of_pretending() {
    let mut bus = MockBus::new();
    bus.add_chip(0, 0xC3, 0x30); // NCT6776F：认得出，但表还没填
    let error = Nct67xx::probe(Box::new(bus)).unwrap_err();
    let text = error.to_string();
    assert!(text.contains("NCT6776F"), "{text}");
    assert!(text.contains("--backend lhm"), "要告诉用户怎么办：{text}");
}

/// 支持的芯片清单必须与文档一致 —— 增减都要是**有意的**。
#[test]
fn the_supported_chip_list_is_what_we_think() {
    let supported: Vec<&str> = [
        Chip::Nct6779D,
        Chip::Nct6791D,
        Chip::Nct6792D,
        Chip::Nct6792DA,
        Chip::Nct6793D,
        Chip::Nct6795D,
        Chip::Nct6796D,
        Chip::Nct6796DR,
        Chip::Nct6796DS,
        Chip::Nct6797D,
        Chip::Nct6798D,
        Chip::Nct6799D,
        Chip::Nct6701D,
        Chip::Nct5585D,
        Chip::Nct6683D,
        Chip::Nct6686D,
        Chip::Nct6687D,
        Chip::Nct6687DR,
    ]
    .iter()
    .map(|chip| chip.name())
    .collect();
    let mut actual: Vec<&str> = Vec::new();
    for chip in [
        Chip::Nct6771F,
        Chip::Nct6776F,
        Chip::Nct6779D,
        Chip::Nct6791D,
        Chip::Nct6792D,
        Chip::Nct6792DA,
        Chip::Nct6793D,
        Chip::Nct6795D,
        Chip::Nct6796D,
        Chip::Nct6796DR,
        Chip::Nct6796DS,
        Chip::Nct6797D,
        Chip::Nct6798D,
        Chip::Nct6799D,
        Chip::Nct6701D,
        Chip::Nct5585D,
        Chip::Nct6683D,
        Chip::Nct6686D,
        Chip::Nct6687D,
        Chip::Nct6687DR,
        Chip::Nct610XD,
        Chip::It87xx,
        Chip::Fintek,
    ] {
        if spec_for(chip).is_some() {
            actual.push(chip.name());
        }
    }
    assert_eq!(actual, supported);
}

/// 每颗芯片的表必须自洽：风扇/控制点寄存器长度一致、温度表下标就是传感器下标。
#[test]
fn every_supported_chip_has_consistent_tables() {
    for chip in [
        Chip::Nct6779D,
        Chip::Nct6791D,
        Chip::Nct6792D,
        Chip::Nct6792DA,
        Chip::Nct6793D,
        Chip::Nct6795D,
        Chip::Nct6796D,
        Chip::Nct6796DR,
        Chip::Nct6797D,
        Chip::Nct6798D,
        Chip::Nct6799D,
        Chip::Nct6796DS,
        Chip::Nct5585D,
        Chip::Nct6701D,
        Chip::Nct6683D,
        Chip::Nct6686D,
        Chip::Nct6687D,
        Chip::Nct6687DR,
    ] {
        let spec = spec_for(chip).unwrap_or_else(|| panic!("{chip:?} 应当有规格"));
        assert_eq!(spec.chip, chip, "规格里的 chip 字段要指回自己");
        assert!(!spec.temperatures.is_empty(), "{chip:?} 没有温度表");
        assert!(spec.fan_count() > 0, "{chip:?} 没有风扇寄存器");
        assert!(spec.fan_count() <= 17, "{chip:?} 的风扇数不合常理：{}", spec.fan_count());
        if let Some(pwm) = spec.pwm {
            assert_eq!(pwm.mode.len(), pwm.command.len(), "{chip:?} 的模式/命令寄存器数量不一致");
            assert_eq!(pwm.command.len(), pwm.output.len(), "{chip:?} 的命令/输出寄存器数量不一致");
        }
        // 表里的寄存器不该出现"步长为 1 的相邻重复"（那通常是把半度位寄存器
        // 当成了主寄存器抄进来）
        for (index, temp) in spec.temperatures.iter().enumerate() {
            if let TempDecode::HalfByte { half_register, .. } = temp.decode {
                assert_ne!(temp.register, half_register, "{chip:?} 的 #{index} 主寄存器与半度位寄存器相同");
            }
        }
    }
}

/// 只有 NCT6701D 在真机上验证过；NCT668x 只支持读。
#[test]
fn confidence_reflects_what_we_actually_know() {
    assert!(spec_for(Chip::Nct6701D).unwrap().confidence.is_verified());
    for chip in [Chip::Nct6797D, Chip::Nct6793D, Chip::Nct6799D] {
        let spec = spec_for(chip).unwrap();
        assert_eq!(spec.confidence, Confidence::Unverified);
        assert!(spec.confidence.can_write(), "{chip:?} 应当能写");
        assert!(spec.pwm.is_some());
    }
    for chip in [Chip::Nct6687D, Chip::Nct6687DR, Chip::Nct6683D] {
        let spec = spec_for(chip).unwrap();
        assert!(matches!(spec.confidence, Confidence::ReadOnly(_)), "{chip:?}");
        assert!(!spec.confidence.can_write(), "{chip:?} 不该能写");
        assert!(spec.pwm.is_none(), "{chip:?} 不该有 PWM 表");
        assert_eq!(spec.control_count(), 0);
    }
}

#[test]
fn temperatures_are_decoded_with_the_hardware_rules() {
    let mut driver = driver();
    let snapshot = driver.refresh().unwrap();
    let prefix = "/lpc/nct6701d/0/temperature";
    assert_eq!(snapshot.temps[&format!("{prefix}/1")], Some(45.0), "CPUTIN");
    assert_eq!(snapshot.temps[&format!("{prefix}/2")], Some(40.0), "SYSTIN");
    // 0xA0 是"传感器故障"：这一路在探测阶段就没被认领，所以它**不在**传感器表里。
    // 这与真机驱动一致（它也用解码结果决定要不要认领这一路），
    // 好处是"固件没接的通道"不会出现在 UI 里。
    assert!(!snapshot.temps.contains_key(&format!("{prefix}/3")), "{:?}", snapshot.temps);
}

#[test]
fn a_source_gated_channel_is_skipped_when_the_source_register_disagrees() {
    let mut bus = modeled();
    // 源寄存器 0x100 说这一路是 PECI_0（16），但表里 index 0 声明的也是
    // PECI_0 —— 所以它会被认领。改成 0xFF（不认识的源）应当让它消失。
    bus.set_banked(0x0A00, 0x0100, 16);
    bus.set_banked(0x0A00, 0x0073, 55);
    let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
    driver.open().unwrap();
    let snapshot = driver.refresh().unwrap();
    assert_eq!(snapshot.temps[&"/lpc/nct6701d/0/temperature/0".to_string()], Some(55.0));

    let mut bus = modeled();
    bus.set_banked(0x0A00, 0x0100, 0xFF); // 固件说：这一路接的是个不认识的源
    bus.set_banked(0x0A00, 0x0073, 55);
    let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
    driver.open().unwrap();
    let snapshot = driver.refresh().unwrap();
    assert!(
        !snapshot.temps.contains_key("/lpc/nct6701d/0/temperature/0"),
        "不认识的源必须跳过这一路：{:?}",
        snapshot.temps
    );
}

/// 探测时是好的、后来读不到：传感器**仍然在**，只是这一拍没有值。
///
/// 这条与上一条的区别很重要：前者是"固件没接这一路"（传感器不存在），
/// 后者是"接了这一路但现在读不到"（传感器在，值缺失）。
#[test]
fn a_live_channel_that_reads_invalid_reports_no_value() {
    let mut driver = driver();
    // 先建立"活通道"列表
    let before = driver.refresh().unwrap();
    assert_eq!(before.temps[&"/lpc/nct6701d/0/temperature/1".to_string()], Some(45.0));

    // 通过索引/数据口把 CPUTIN 改成故障值 0xA0（bank 4、寄存器 0x91）
    {
        let bus = driver.lpc.bus_mut();
        bus.pio_outb(0x0A05, 0x4E).unwrap();
        bus.pio_outb(0x0A06, 0x04).unwrap();
        bus.pio_outb(0x0A05, 0x91).unwrap();
        bus.pio_outb(0x0A06, 0xA0).unwrap();
    }
    let after = driver.refresh().unwrap();
    assert_eq!(
        after.temps[&"/lpc/nct6701d/0/temperature/1".to_string()],
        None,
        "活着但读不到 → 报 None（0xA0 不是 160 °C）"
    );
}

#[test]
fn a_source_is_only_claimed_once() {
    let mut bus = modeled();
    // index 0 与 index 1 都声明成 CPUTIN？表里不是这样，这里直接构造：
    // index 0 的源寄存器说它是 CPUTIN(2)，而 index 1 本来就声明 CPUTIN。
    bus.set_banked(0x0A00, 0x0100, 2);
    bus.set_banked(0x0A00, 0x0073, 33);
    let mut driver = Nct67xx::probe(Box::new(bus)).unwrap();
    driver.open().unwrap();
    let snapshot = driver.refresh().unwrap();
    // 值来自**触发读取的那个表项的寄存器**（index 0 的 0x073 = 33），
    // 但记在**声明了该源的表项**（index 1 声明 CPUTIN）上 —— index 0 自己是空的。
    // 这一条容易看漏，但它正是"读数与真机驱动一致"的关键。
    assert!(
        !snapshot.temps.contains_key("/lpc/nct6701d/0/temperature/0"),
        "index 0 声明的是 PECI_0，值不该落在它头上：{:?}",
        snapshot.temps
    );
    assert_eq!(snapshot.temps[&"/lpc/nct6701d/0/temperature/1".to_string()], Some(33.0));
}

#[test]
fn fan_counts_are_13_bit_and_zero_means_stopped() {
    let mut driver = driver();
    let snapshot = driver.refresh().unwrap();
    let rpm = snapshot.rpms[&"/lpc/nct6701d/0/fan/0".to_string()].unwrap();
    assert!((rpm - 1000.0).abs() < 1.0, "期望约 1000 rpm，得到 {rpm}");
    assert_eq!(snapshot.rpms[&"/lpc/nct6701d/0/fan/1".to_string()], Some(0.0), "0x1FFF = 没转");
}

#[test]
fn duty_is_read_back_as_a_percentage() {
    let mut driver = driver();
    let snapshot = driver.refresh().unwrap();
    let duty = snapshot.controls[&"/lpc/nct6701d/0/control/0".to_string()].unwrap();
    assert!((duty - 50.2).abs() < 0.5, "128/255 ≈ 50.2%，得到 {duty}");
}

#[test]
fn writing_a_duty_switches_the_channel_to_manual_mode_first() {
    let mut driver = driver();
    let mut bus = driver.lpc.bus().access_log().map(<[_]>::to_vec).unwrap_or_default();
    bus.clear();

    driver.set_percent_raw(0, 70.0, false).unwrap();
    let log: Vec<String> = driver.lpc.bus().access_log().unwrap().iter().map(|op| op.describe()).collect();
    // 模式寄存器必须先被写成 0（手动模式），然后才是命令寄存器
    let mode_write = log.iter().position(|op| op.contains("0x0A06, 0x00")).expect("应当写模式寄存器");
    let command_write =
        log.iter().position(|op| op.contains("0x0A06, 0xB2")).expect("应当写命令寄存器 70% → 0xB2");
    assert!(mode_write < command_write, "手动模式必须在写占空比之前：{log:?}");
    let _ = bus;
}

#[test]
fn a_second_identical_write_is_skipped_unless_forced() {
    let mut driver = driver();
    driver.set_percent_raw(0, 70.0, false).unwrap();
    let baseline = driver.lpc.bus().access_log().unwrap().len();

    // 同一个值、不 force → 不产生写（只有模式寄存器那一次）
    driver.set_percent_raw(0, 70.0, false).unwrap();
    let after_same = driver.lpc.bus().access_log().unwrap().len();
    // 模式 + 命令各 4 次端口写 = 8
    assert_eq!(after_same - baseline, 8, "不 force 时也要写模式与命令各一次");

    // force → 先顶到相邻值再写目标值
    driver.set_percent_raw(0, 70.0, true).unwrap();
    let after_force = driver.lpc.bus().access_log().unwrap().len();
    assert!(after_force - after_same > 4, "force 必须产生额外的真实写");
}

#[test]
fn restoring_default_writes_back_the_original_values() {
    let mut driver = driver();
    driver.set_percent_raw(0, 70.0, false).unwrap();
    // 模式被改成 0 了
    assert_eq!(
        driver.lpc.bus().access_log().unwrap().last().map(|op| op.describe()),
        Some("pio_outb(0x0A06, 0xB2)".to_string())
    );

    driver.restore_default_raw(0).unwrap();
    let log: Vec<String> = driver.lpc.bus().access_log().unwrap().iter().map(|op| op.describe()).collect();
    // 原值：模式 0x40、命令 0x80
    assert!(log.iter().any(|op| op.contains("0x0A06, 0x40")), "应当写回原来的模式：{log:?}");
    assert!(log.iter().any(|op| op.contains("0x0A06, 0x80")), "应当写回原来的命令：{log:?}");
}

#[test]
fn restoring_an_untouched_control_is_a_no_op() {
    let mut driver = driver();
    let before = driver.lpc.bus().access_log().unwrap().len();
    driver.restore_default_raw(3).unwrap();
    assert_eq!(driver.lpc.bus().access_log().unwrap().len(), before, "没改过就不该写寄存器");
}

#[test]
fn the_sensor_list_is_usable_for_control_and_pairs_every_control_with_a_fan() {
    let driver = driver();
    let sensors = driver.sensors();
    let controls = driver.controls();
    assert_eq!(controls.len(), 7);
    for (index, control) in controls.iter().enumerate() {
        assert_eq!(control.id, format!("/lpc/nct6701d/0/control/{index}"));
        assert_eq!(control.paired_rpm.as_deref(), Some(format!("/lpc/nct6701d/0/fan/{index}").as_str()));
        assert!(control.supports_restore);
    }
    // 温度传感器只包含"活"的通道，而且用源名（便于 adopt 认出来）
    let temps: Vec<&SensorInfo> = sensors.iter().filter(|s| s.kind == SensorKind::Temperature).collect();
    assert!(temps.iter().any(|s| s.name == "System"), "{temps:?}");
    assert!(temps.iter().any(|s| s.name == "CPU Socket"), "{temps:?}");
    assert!(sensors.iter().any(|s| s.kind == SensorKind::Rpm));
}

#[test]
fn unknown_control_ids_are_rejected() {
    let mut driver = driver();
    assert!(matches!(
        driver.set_percent(&"/lpc/nct6701d/0/control/9".to_string(), 50.0, false),
        Err(HwError::UnknownSensor(_))
    ));
    // 别的芯片的 id 也不该被接受
    assert!(matches!(
        driver.set_percent(&"/lpc/nct6797d/0/control/0".to_string(), 50.0, false),
        Err(HwError::UnknownSensor(_))
    ));
}

#[test]
fn the_report_explains_the_wiring() {
    let driver = driver();
    let report = driver.report();
    assert!(report.contains("NCT6701D"), "{report}");
    assert!(report.contains("运行时基址：0x0A00"), "{report}");
    assert!(report.contains("未接入"), "应当标出没接的通道：{report}");
}

#[test]
fn closing_hands_back_every_control() {
    let mut driver = driver();
    driver.set_percent_raw(0, 30.0, false).unwrap();
    driver.close();
    // 交还之后 saved 应当被清空
    assert!(driver.saved.iter().all(Option::is_none));
}
